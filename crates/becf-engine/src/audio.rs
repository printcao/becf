//! 音频后端（2026-12-11 用户批准最小集；解码器按实测替换）。
//!
//! **实测推翻原选型**：源 `refs\engine-main\assets\audio` 的 195 个 `.ogg` 全部是
//! **Ogg/Opus**（首包标识 `OpusHead`，RFC 7845），不是 Vorbis——`lewton 0.10.2`
//! 实测对第一个文件即返回 `BadHeader(NotVorbisHeader)`，一个字节都解不出。
//! 故解码器替换为 **`opus-pure 0.2.6`**（BSD-3-Clause、**零依赖**、纯 Rust、
//! 自带 Ogg 封装层），`cpal 0.18.2` 不变。两者仍静态链入 `mainstream.dll`。
//!
//! 边界（硬要求）：
//! * 两个 crate 都是静态链入 `mainstream.dll` 的 rlib 依赖，**不产生任何外部 exe/dll**，
//!   不加载第三方运行库，不涉及 `pyflow.dll`；G18 四件套口径不变。
//! * 只做「Ogg/Opus 解码 → PCM 混音 → 默认输出设备」这一段。
//! * 设备不可用/解码失败一律**返回 Err 并记录原因**，绝不静默回退到占位音或静音假装成功。
//!
//! 组成：
//! * [`decode_ogg`]：委托 `becf_assets::audio`（opus-pure）解码成 f32 interleaved；同时给出 granule 总帧数，
//!   用于与解码计数交叉核对"时长是否正确"。
//! * [`AudioEngine`]：cpal 输出流 + 软件混音（多语音、循环、主音量、统计计数器）。
//! * [`play_sfx`]：脚本侧 `sfx_play(name)` 的落地实现（名字 → 外部音频目录里的 .ogg）。
//! * [`selftest`]：`BECF_AUDIO_TEST=<file.ogg>` 触发的自检，跑在 mainstream.dll 内部，
//!   用来证明"这个 dll 自己能解码、能出声、音量线性、时长正确"。

use std::collections::HashMap;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

/// 一条解码后的音频片段（f32 interleaved，-1.0..=1.0）。
///
/// 解码本体在 `becf_assets::audio`：烘焙工具（`bfpack`）与运行期引擎共用同一份实现，
/// 不会出现"工具里校验过、运行时用另一套解码"的漂移。
pub type Clip = becf_assets::audio::DecodedAudio;

/// 从磁盘解码 Ogg/Opus。
pub fn decode_ogg(path: &Path) -> Result<Clip, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("读取失败 {}: {e}", path.display()))?;
    decode_bytes(&bytes).map_err(|e| format!("{}: {e}", path.display()))
}

/// 从内存解码 WAV/Ogg（`.bf` 的 `AUD1` 段、bundle PCM 之外的旧路径都走这里）。
pub fn decode_bytes(bytes: &[u8]) -> Result<Clip, String> {
    // WAV/OGG 分派与 WAV 解码已下沉到 becf-assets：打包器（bundle-audio）与
    // 运行期共用同一份实现，避免"工具能解、引擎不能解"的漂移。
    becf_assets::audio::decode_any_audio(bytes)
}

/// 从磁盘解码：按魔数自动选 WAV 或 Ogg/Opus（引擎全部入口共用）。
pub fn decode_file(path: &Path) -> Result<Clip, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("读取失败 {}: {e}", path.display()))?;
    decode_bytes(&bytes).map_err(|e| format!("{}: {e}", path.display()))
}

/// 最小 WAV 解码：PCM u8 / PCM i16 / IEEE float32。
///
/// 实现已下沉到 [`becf_assets::audio::decode_wav_bytes`]（打包期 bundle-audio
/// 与运行期共用）；这里保留引擎侧 pub 签名，旧调用方/单测无需改动。
pub fn decode_wav_bytes(bytes: &[u8]) -> Result<Clip, String> {
    becf_assets::audio::decode_wav_bytes(bytes)
}

/// 写 16-bit PCM 单声道 WAV（离线复听 / 测试证据）。
pub fn write_wav_mono(path: &Path, samples: &[f32], sr: u32) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let data_len = (samples.len() * 2) as u32;
    let mut out = Vec::with_capacity(44 + data_len as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&sr.to_le_bytes());
    out.extend_from_slice(&(sr * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
        let v = (s.clamp(-1.0, 1.0) * 32767.0) as i16;
        out.extend_from_slice(&v.to_le_bytes());
    }
    std::fs::write(path, &out).map_err(|e| format!("写 WAV 失败 {}: {e}", path.display()))
}
// ── 混音状态（音频线程与主线程共享） ────────────────────────────────────────

struct Voice {
    data: Arc<Vec<f32>>,
    pos: usize,
    volume: f32,
    looped: bool,
    finished: bool,
}

#[derive(Default)]
struct MixerState {
    voices: Vec<Voice>,
    master: f32,
    out_channels: u16,
    /// 已写给设备的帧数（每声道）。
    frames: u64,
    /// 回调次数。
    calls: u64,
    /// 本次统计窗口内样本峰值绝对值。
    peak: f32,
    sum_sq: f64,
    sample_count: u64,
}

impl MixerState {
    fn render(&mut self, out: &mut [f32]) {
        out.fill(0.0);
        let ch = self.out_channels as usize;
        if ch == 0 {
            return;
        }
        for v in self.voices.iter_mut() {
            if v.finished {
                continue;
            }
            let mut written = 0usize;
            while written < out.len() {
                if v.data.is_empty() {
                    v.finished = true;
                    break;
                }
                let avail = v.data.len() - v.pos;
                let n = avail.min(out.len() - written);
                for k in 0..n {
                    out[written + k] += v.data[v.pos + k] * v.volume;
                }
                written += n;
                v.pos += n;
                if v.pos >= v.data.len() {
                    if v.looped {
                        v.pos = 0;
                    } else {
                        v.finished = true;
                        break;
                    }
                }
            }
        }
        let master = self.master;
        if master != 1.0 {
            for s in out.iter_mut() {
                *s *= master;
            }
        }
        let mut peak = 0f32;
        let mut sq = 0f64;
        for s in out.iter() {
            let a = s.abs();
            if a > peak {
                peak = a;
            }
            sq += (*s as f64) * (*s as f64);
        }
        self.frames += (out.len() / ch) as u64;
        self.calls += 1;
        if peak > self.peak {
            self.peak = peak;
        }
        self.sum_sq += sq;
        self.sample_count += out.len() as u64;
        self.voices.retain(|v| !v.finished);
    }

    fn reset_stats(&mut self) {
        self.peak = 0.0;
        self.sum_sq = 0.0;
        self.sample_count = 0;
    }
}

/// 一次统计窗口的读数。
#[derive(Debug, Clone, Copy, Default)]
pub struct Stats {
    pub frames: u64,
    pub calls: u64,
    pub peak: f32,
    pub rms: f32,
}

/// 输出设备 + 混音器。持有 `cpal::Stream`（drop 即停声）。
pub struct AudioEngine {
    _stream: cpal::Stream,
    state: Arc<Mutex<MixerState>>,
    pub device_name: String,
    pub out_rate: u32,
    pub out_channels: u16,
    pub sample_format: String,
}

impl AudioEngine {
    pub fn new() -> Result<Self, String> {
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .ok_or_else(|| "无默认音频输出设备".to_string())?;
        let device_name = device
            .description()
            .map(|d| d.name().to_string())
            .unwrap_or_else(|_| "?".to_string());
        // 优先选 48 kHz / F32 / 双声道的原生配置：Opus 解码本身就是 48 kHz，
        // 命中就不需要重采样（默认设备可能是 192 kHz，直接开会白跑 4 倍插值）。
        let mut native48: Option<cpal::SupportedStreamConfig> = None;
        if let Ok(ranges) = device.supported_output_configs() {
            for r in ranges {
                if r.sample_format() == cpal::SampleFormat::F32
                    && r.channels() == 2
                    && r.min_sample_rate() <= 48_000
                    && r.max_sample_rate() >= 48_000
                {
                    native48 = Some(r.with_sample_rate(48_000));
                    break;
                }
            }
        }
        let supported = match native48 {
            Some(c) => c,
            None => device
                .default_output_config()
                .map_err(|e| format!("读取默认输出配置失败: {e}"))?,
        };
        let sample_format = supported.sample_format();
        let out_rate = supported.sample_rate();
        let out_channels = supported.channels();
        let cfg = supported.config();

        let state = Arc::new(Mutex::new(MixerState {
            master: 1.0,
            out_channels,
            ..Default::default()
        }));

        let err_state = state.clone();
        let err_fn = move |e: cpal::Error| {
            eprintln!("[audio] 输出流错误: {e}");
            if let Ok(mut s) = err_state.lock() {
                // 只记录，不 panic：音频线程出错不应带走主循环
                s.master = s.master.clamp(0.0, 4.0);
            }
        };

        let stream = match sample_format {
            cpal::SampleFormat::F32 => {
                let st = state.clone();
                device
                    .build_output_stream(
                        cfg,
                        move |data: &mut [f32], _| {
                            if let Ok(mut s) = st.lock() {
                                s.render(data);
                            } else {
                                data.fill(0.0);
                            }
                        },
                        err_fn,
                        None,
                    )
                    .map_err(|e| format!("建 F32 输出流失败: {e}"))?
            }
            cpal::SampleFormat::I16 => {
                let st = state.clone();
                let mut scratch: Vec<f32> = Vec::new();
                device
                    .build_output_stream(
                        cfg,
                        move |data: &mut [i16], _| {
                            scratch.resize(data.len(), 0.0);
                            if let Ok(mut s) = st.lock() {
                                s.render(&mut scratch);
                            } else {
                                scratch.fill(0.0);
                            }
                            for (o, v) in data.iter_mut().zip(scratch.iter()) {
                                *o = (v.clamp(-1.0, 1.0) * 32767.0) as i16;
                            }
                        },
                        err_fn,
                        None,
                    )
                    .map_err(|e| format!("建 I16 输出流失败: {e}"))?
            }
            other => {
                return Err(format!(
                    "设备默认采样格式 {other:?} 未实现（当前只接 F32/I16），不静默降级"
                ))
            }
        };
        stream
            .play()
            .map_err(|e| format!("启动输出流失败: {e}"))?;
        Ok(AudioEngine {
            _stream: stream,
            state,
            device_name,
            out_rate,
            out_channels,
            sample_format: format!("{:?}", sample_format),
        })
    }

    /// 把片段按设备采样率/声道数就地重采样并送入混音器。
    /// 采样率不同用线性插值；声道不足用末声道补齐，多余声道丢弃。
    pub fn play(&self, clip: &Clip, volume: f32, looped: bool) -> Result<(), String> {
        let data = conform(clip, self.out_rate, self.out_channels);
        if data.is_empty() {
            return Err("片段为空（0 样本）".to_string());
        }
        let mut s = self.state.lock().map_err(|_| "混音器锁中毒".to_string())?;
        s.voices.push(Voice {
            data,
            pos: 0,
            volume: volume.clamp(0.0, 4.0),
            looped,
            finished: false,
        });
        Ok(())
    }

    /// 把任意 PCM（自带采样率/声道数）塞进设备混音器：`declared_rate` 填“有效采样率”
    /// （`源采样率×pitch`），conform 会按它重采样，从而得到 pitch 变速；loop 由混音器保持。
    pub fn enqueue_pcm(
        &self,
        samples: Vec<f32>,
        channels: u16,
        declared_rate: u32,
        volume: f32,
        looped: bool,
    ) -> Result<(), String> {
        if samples.is_empty() {
            return Err("片段为空（0 样本）".to_string());
        }
        let ch = channels.max(1);
        let clip = Clip {
            codec: 0,
            sample_rate: declared_rate.max(1),
            channels: ch,
            source_rate: declared_rate.max(1),
            pre_skip: 0,
            frames: (samples.len() / ch as usize) as u64,
            granule_frames: None,
            packets: 1,
            peak: 0.0,
            rms: 0.0,
            samples,
        };
        let data = conform(&clip, self.out_rate, self.out_channels);
        if data.is_empty() {
            return Err("重采样后为空".to_string());
        }
        let mut s = self.state.lock().map_err(|_| "混音器锁中毒".to_string())?;
        s.voices.push(Voice {
            data,
            pos: 0,
            volume: volume.clamp(0.0, 4.0),
            looped,
            finished: false,
        });
        Ok(())
    }
    pub fn set_master(&self, v: f32) {
        if let Ok(mut s) = self.state.lock() {
            s.master = v.clamp(0.0, 4.0);
        }
    }

    pub fn master(&self) -> f32 {
        self.state.lock().map(|s| s.master).unwrap_or(0.0)
    }

    pub fn stop_all(&self) {
        if let Ok(mut s) = self.state.lock() {
            s.voices.clear();
        }
    }

    pub fn active_voices(&self) -> usize {
        self.state.lock().map(|s| s.voices.len()).unwrap_or(0)
    }

    /// 取当前累计读数，并可通过 `reset` 开一个新窗口。
    pub fn stats(&self, reset: bool) -> Stats {
        let Ok(mut s) = self.state.lock() else {
            return Stats::default();
        };
        let rms = if s.sample_count == 0 {
            0.0
        } else {
            (s.sum_sq / s.sample_count as f64).sqrt() as f32
        };
        let out = Stats {
            frames: s.frames,
            calls: s.calls,
            peak: s.peak,
            rms,
        };
        if reset {
            s.reset_stats();
        }
        out
    }
}

/// 采样率/声道适配：输出 f32 interleaved。
fn conform(clip: &Clip, rate: u32, ch: u16) -> Arc<Vec<f32>> {
    let src_ch = clip.channels as usize;
    let dst_ch = ch as usize;
    if src_ch == 0 || dst_ch == 0 || clip.samples.is_empty() {
        return Arc::new(Vec::new());
    }
    if clip.sample_rate == rate && clip.channels == ch {
        return Arc::new(clip.samples.clone());
    }
    let src_frames = clip.samples.len() / src_ch;
    let dst_frames = ((src_frames as f64) * (rate as f64) / (clip.sample_rate as f64)).round() as usize;
    let mut out = Vec::with_capacity(dst_frames * dst_ch);
    let step = clip.sample_rate as f64 / rate as f64;
    for i in 0..dst_frames {
        let sp = i as f64 * step;
        let i0 = sp.floor() as usize;
        let i1 = (i0 + 1).min(src_frames - 1);
        let t = (sp - i0 as f64) as f32;
        for c in 0..dst_ch {
            let sc = c.min(src_ch - 1);
            let a = clip.samples[i0 * src_ch + sc];
            let b = clip.samples[i1 * src_ch + sc];
            out.push(a + (b - a) * t);
        }
    }
    Arc::new(out)
}

// ── 全局实例 ────────────────────────────────────────────────────────────────

/// 为什么不是 `OnceLock<AudioEngine>`：`cpal::Stream` 必须**在进程退出前 drop**，
/// 否则音频线程还在回调时库被卸载，进程以 `0xC0000602`(fail-fast) 结束（实测过）。
/// 放进 Mutex<Option<..>> 才能 `shutdown()` 主动停流。
struct EngineSlot {
    tried: bool,
    engine: Option<AudioEngine>,
    err: Option<String>,
}

static ENGINE: Mutex<EngineSlot> = Mutex::new(EngineSlot {
    tried: false,
    engine: None,
    err: None,
});

fn ensure_engine(slot: &mut EngineSlot) -> Result<(), String> {
    if !slot.tried {
        slot.tried = true;
        match AudioEngine::new() {
            Ok(e) => slot.engine = Some(e),
            Err(e) => {
                eprintln!("[audio] 输出设备初始化失败: {e}");
                slot.err = Some(e);
            }
        }
    }
    if let Some(e) = &slot.err {
        return Err(e.clone());
    }
    if slot.engine.is_none() {
        return Err("音频引擎未就绪".to_string());
    }
    Ok(())
}

/// 取全局音频引擎执行一段操作（首次调用时建流）。错误会缓存并原样返回。
pub fn with_engine<T>(f: impl FnOnce(&AudioEngine) -> T) -> Result<T, String> {
    let mut slot = ENGINE.lock().map_err(|_| "音频引擎锁中毒".to_string())?;
    ensure_engine(&mut slot)?;
    let e = slot.engine.as_ref().ok_or("音频引擎未就绪")?;
    Ok(f(e))
}

/// 主动停流并释放设备（进程退出/切场景时调用）。返回是否真的有流被释放。
pub fn shutdown() -> bool {
    match ENGINE.lock() {
        Ok(mut slot) => {
            let had = slot.engine.take();
            let dropped = had.is_some();
            drop(had);
            // 允许下次重新初始化
            slot.tried = false;
            slot.err = None;
            dropped
        }
        Err(_) => false,
    }
}

/// 音频资源根目录：`BECF_AUDIO_DIR` > exe 邻近 `audio/` / `assets/audio/` > cwd。
pub fn audio_root() -> PathBuf {
    if let Some(v) = std::env::var_os("BECF_AUDIO_DIR") {
        return PathBuf::from(v);
    }
    let mut cands: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(d) = exe.parent() {
            cands.push(d.join("audio"));
            cands.push(d.join("assets").join("audio"));
            cands.push(d.join("..").join("assets").join("audio"));
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        cands.push(cwd.join("assets").join("audio"));
        cands.push(cwd.join("audio"));
    }
    cands
        .iter()
        .find(|p| p.is_dir())
        .cloned()
        .unwrap_or_else(|| PathBuf::from("assets/audio"))
}

// ── 单文件音频包 BECFAST1（assets） ─────────────────────────────────────────
//
// 正式包口径：全部音频在打包期解码成 s16le 并编译进**单个无扩展名文件 `assets`**
// （容器见 `becf_assets::audio_bundle`）。运行期优先按项目相对路径 / asset_id /
// stem 双键取 PCM，命中即不再解码；找不到才回落开发态 `assets/audio` 目录与
// asset.json 清单。

struct BundleEntry {
    bundle: becf_assets::audio_bundle::AudioBundle,
    /// path_key → 已转 f32 的片段缓存（同一音效每次开火不重复转换）。
    clips: Mutex<HashMap<String, Arc<Clip>>>,
}

static BUNDLE_STORE: OnceLock<Mutex<HashMap<PathBuf, Arc<BundleEntry>>>> = OnceLock::new();
/// 坏包路径只告警一次，避免每帧刷错误日志。
static BUNDLE_BAD_LOGGED: OnceLock<Mutex<std::collections::HashSet<PathBuf>>> = OnceLock::new();

/// 音频包候选位置：`BECF_AUDIO_BUNDLE` 显式指定 > 项目根/exe/cwd 下的
/// `assets`（文件）与 `assets/assets`（assets 仍是模型目录时的放置位）。
fn bundle_candidate_files(project: &Path) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    roots.push(project.to_path_buf());
    if let Ok(exe) = std::env::current_exe() {
        if let Some(d) = exe.parent() {
            roots.push(d.to_path_buf());
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        roots.push(cwd);
    }
    let mut out = Vec::new();
    if let Some(p) = std::env::var_os("BECF_AUDIO_BUNDLE") {
        out.push(PathBuf::from(p));
    }
    for r in roots {
        out.push(r.join("assets"));
        out.push(r.join("assets").join("assets"));
    }
    out
}

/// 打开并缓存第一个可用的音频包；坏包告警一次后继续找下一个候选。
fn find_bundle(project: &Path) -> Option<Arc<BundleEntry>> {
    let store = BUNDLE_STORE.get_or_init(|| Mutex::new(HashMap::new()));
    let bad_logged = BUNDLE_BAD_LOGGED.get_or_init(|| Mutex::new(std::collections::HashSet::new()));

    for cand in bundle_candidate_files(project) {
        if !cand.is_file() {
            continue;
        }
        if let Ok(map) = store.lock() {
            if let Some(e) = map.get(&cand) {
                return Some(e.clone());
            }
        }
        let bytes = match std::fs::read(&cand) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("[audio] 音频包读取失败 {}: {e}", cand.display());
                continue;
            }
        };
        match becf_assets::audio_bundle::AudioBundle::open(bytes) {
            Ok(bundle) => {
                let n = bundle.clips().len();
                eprintln!(
                    "[audio] bundle loaded path={} clips={n}",
                    cand.display()
                );
                let entry = Arc::new(BundleEntry {
                    bundle,
                    clips: Mutex::new(HashMap::new()),
                });
                if let Ok(mut map) = store.lock() {
                    map.insert(cand, entry.clone());
                }
                return Some(entry);
            }
            Err(e) => {
                let already = bad_logged
                    .lock()
                    .map(|mut s| !s.insert(cand.clone()))
                    .unwrap_or(false);
                if !already {
                    eprintln!(
                        "[audio] 音频包解析失败 {}: {e}（回落开发态目录）",
                        cand.display()
                    );
                }
            }
        }
    }
    None
}

/// 只查 bundle（不做目录回退）。命中返回缓存的 f32 片段。
pub fn try_bundle_clip(project: &Path, query: &str) -> Option<Arc<Clip>> {
    let entry = find_bundle(project)?;
    let idx = entry.bundle.resolve_index(query)?;
    let key = entry.bundle.meta(idx).path_key.clone();
    if let Ok(cache) = entry.clips.lock() {
        if let Some(c) = cache.get(&key) {
            return Some(c.clone());
        }
    }
    let clip = entry.bundle.clip_f32(idx).ok()?;
    let arc = Arc::new(clip);
    if let Ok(mut cache) = entry.clips.lock() {
        cache.insert(key, arc.clone());
    }
    Some(arc)
}

/// 场景 `AudioSource.clip` 统一解析：**先查单文件 `assets` 包**（项目相对路径 /
/// asset_id / stem 双键，命中即返回 PCM 片段），未命中再走开发态目录与
/// asset.json 清单（[`crate::asset_import::resolve_audio_clip`]）。
///
/// 命中日志固定为 `[audio] clip=<查询串> source=bundle`；目录回退为
/// `source=dir`。两者都失败时返回 Err（不返回静音）。
pub fn resolve_audio_clip(project: &Path, clip: &str) -> Result<Arc<Clip>, String> {
    let c = clip.trim();
    if c.is_empty() {
        return Err("AudioSource.clip 为空".to_string());
    }

    if let Some(arc) = try_bundle_clip(project, c) {
        eprintln!("[audio] clip={c} source=bundle");
        return Ok(arc);
    }

    // 开发态回退：绝对路径 / 项目相对路径 / 裸 asset_id（读 asset.json）。
    let path = crate::asset_import::resolve_audio_clip(project, c)?;
    let decoded = decode_file(&path)?;
    eprintln!(
        "[audio] clip={c} source=dir path={}",
        path.display()
    );
    Ok(Arc::new(decoded))
}

/// sfx 名字解析用的项目根：从 `…/assets/audio` 上溯两级；否则用 cwd。
fn sfx_project_root() -> PathBuf {
    let ar = audio_root();
    let is_audio_dir = ar
        .file_name()
        .and_then(|n| n.to_str())
        .map(|n| n.eq_ignore_ascii_case("audio"))
        .unwrap_or(false);
    if is_audio_dir {
        if let Some(assets_dir) = ar.parent() {
            let is_assets = assets_dir
                .file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.eq_ignore_ascii_case("assets"))
                .unwrap_or(false);
            if is_assets {
                if let Some(proj) = assets_dir.parent() {
                    return proj.to_path_buf();
                }
            }
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// 名字 → 文件：`sfx_play("amb_fire")`、`sfx_play("ambience/amb_fire.ogg")` 都认。
#[derive(Default)]
struct SoundBank {
    index: HashMap<String, PathBuf>,
    clips: Mutex<HashMap<PathBuf, Arc<Clip>>>,
    /// `.bf` 音频卷：stem(小写) → .bf 路径。
    bf_index: HashMap<String, PathBuf>,
    bf_clips: Mutex<HashMap<PathBuf, Arc<Clip>>>,
}

static BANK: OnceLock<Result<(SoundBank, PathBuf), String>> = OnceLock::new();

/// `.bf` 音频卷根目录列表（按优先级）：`BECF_BF_DIR/audio` → exe 邻近 `assets/bf/audio` → cwd。
/// 说明：`BECF_BF_DIR` 以前只在模型运行期被无视，这里**明确支持**它。
pub fn bf_audio_roots() -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = Vec::new();
    if let Some(d) = std::env::var_os("BECF_BF_DIR") {
        v.push(PathBuf::from(&d).join("audio"));
        v.push(PathBuf::from(d));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(d) = exe.parent() {
            v.push(d.join("assets").join("bf").join("audio"));
            v.push(d.join("..").join("assets").join("bf").join("audio"));
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        v.push(cwd.join("assets").join("bf").join("audio"));
        v.push(cwd.join("bf").join("audio"));
    }
    v
}

fn bank() -> Result<&'static (SoundBank, PathBuf), String> {
    match BANK.get_or_init(|| {
        let root = audio_root();
        let mut files = Vec::new();
        if root.is_dir() {
            collect_ext(&root, "ogg", &mut files, 0);
        }
        let mut index = HashMap::new();
        for f in &files {
            if let Some(stem) = f.file_stem().and_then(|s| s.to_str()) {
                index.insert(stem.to_ascii_lowercase(), f.clone());
            }
        }
        // `.bf` 音频卷（由 `bfpack bake-audio` 产出）：与外部 .ogg 目录共存，
        // 外部目录优先（用户口径：音频资产先走外部目录），.bf 作为正式包形态。
        let mut bf_index = HashMap::new();
        let mut bf_files = Vec::new();
        for r in bf_audio_roots() {
            if r.is_dir() {
                collect_ext(&r, "bf", &mut bf_files, 0);
            }
        }
        for f in &bf_files {
            if let Some(stem) = f.file_stem().and_then(|s| s.to_str()) {
                bf_index.insert(stem.to_ascii_lowercase(), f.clone());
            }
        }
        if index.is_empty() && bf_index.is_empty() {
            return Err(format!(
                "音频来源为空：外部目录 {} 无 .ogg，且 BECF_BF_DIR/exe 邻近目录无 audio/*.bf",
                root.display()
            ));
        }
        Ok((
            SoundBank {
                index,
                clips: Mutex::new(HashMap::new()),
                bf_index,
                bf_clips: Mutex::new(HashMap::new()),
            },
            root,
        ))
    }) {
        Ok(v) => Ok(v),
        Err(e) => Err(e.clone()),
    }
}

fn collect_ext(dir: &Path, ext: &str, out: &mut Vec<PathBuf>, depth: usize) {
    if depth > 8 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            collect_ext(&p, ext, out, depth + 1);
        } else if p
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| s.eq_ignore_ascii_case(ext))
            .unwrap_or(false)
        {
            out.push(p);
        }
    }
}

/// 名字 → 来源。`SfxSource::Ogg` 走外部文件，`SfxSource::Bf` 走 `.bf` 的 AUD1 段。
enum SfxSource {
    Ogg(PathBuf),
    Bf(PathBuf),
}

fn resolve(name: &str) -> Option<SfxSource> {
    let (bank, root) = bank().ok()?;
    let n = name.trim();
    if n.is_empty() {
        return None;
    }
    let lower = n.to_ascii_lowercase();
    let direct = root.join(n);
    if (lower.ends_with(".ogg") || n.contains('/') || n.contains('\\')) && direct.is_file() {
        return Some(SfxSource::Ogg(direct));
    }
    let stem = lower.strip_suffix(".ogg").unwrap_or(&lower).to_string();
    // 允许 "ambience/amb_fire" 这种带相对目录但没扩展名的写法
    let stem = stem.rsplit(['/', '\\']).next().unwrap_or(&stem).to_string();
    if let Some(p) = bank.index.get(&stem) {
        return Some(SfxSource::Ogg(p.clone()));
    }
    bank.bf_index.get(&stem).cloned().map(SfxSource::Bf)
}

fn clip_for(path: &Path) -> Result<Arc<Clip>, String> {
    let (bank, _) = bank()?;
    {
        let cache = bank.clips.lock().map_err(|_| "音频缓存锁中毒")?;
        if let Some(c) = cache.get(path) {
            return Ok(c.clone());
        }
    }
    let clip = Arc::new(decode_ogg(path)?);
    let mut cache = bank.clips.lock().map_err(|_| "音频缓存锁中毒")?;
    cache.insert(path.to_path_buf(), clip.clone());
    Ok(clip)
}

/// 从 `.bf` 里取 `AUD1` 段并解码（带缓存）。
///
/// 注意：这里**不依赖 bank 索引**——显式给出一个 `.bf` 路径时（自检、脚本直接引用）必须能直接打开，
/// 不能因为外部音频目录不存在就整体失败。
fn clip_from_bf(path: &Path) -> Result<Arc<Clip>, String> {
    static BF_CACHE: OnceLock<Mutex<HashMap<PathBuf, Arc<Clip>>>> = OnceLock::new();
    let cache = BF_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    {
        let c = cache.lock().map_err(|_| "音频缓存锁中毒")?;
        if let Some(hit) = c.get(path) {
            return Ok(hit.clone());
        }
    }
    let vol = becf_assets::bf::BfVolume::open(&path.to_string_lossy())
        .map_err(|e| format!("打开 .bf 失败 {}: {e}", path.display()))?;
    // 一个音频卷只允许一个 AUD1 段；多于一个属于烘焙错误，明确报错而不是"挑第一个"。
    let aud_ids: Vec<usize> = (0..vol.seg_count())
        .filter(|i| {
            vol.segment(*i)
                .map(|s| s.kind == becf_assets::bf::SegKind::Audio)
                .unwrap_or(false)
        })
        .collect();
    if aud_ids.len() != 1 {
        return Err(format!(
            "{} 里 AUD1 段数={}（应为 1）",
            path.display(),
            aud_ids.len()
        ));
    }
    let seg = vol
        .segment_bytes(aud_ids[0])
        .map_err(|e| format!("{}: 读 AUD1 段失败: {e}", path.display()))?;
    let (hdr, payload) =
        becf_assets::audio::parse_audio_segment(seg).map_err(|e| format!("{}: {e}", path.display()))?;
    let clip = Arc::new(decode_bytes(payload)?);
    if clip.frames != hdr.frames {
        return Err(format!(
            "{} 段头 frames={} 与实际解码 {} 不符",
            path.display(),
            hdr.frames,
            clip.frames
        ));
    }
    let mut c = cache.lock().map_err(|_| "音频缓存锁中毒")?;
    c.insert(path.to_path_buf(), clip.clone());
    Ok(clip)
}

// ── 3D 衰减 ────────────────────────────────────────────────────────────────

/// 听者位置（世界坐标，米）。由 `camera_set` 每帧更新。
static LISTENER: Mutex<[f32; 3]> = Mutex::new([0.0, 0.0, 0.0]);

/// 3D 衰减参考距离默认值（米）：此距离内为 1.0，超出按 1/(1+(d/r)^2) 衰减。
pub const ATTEN_REF_DIST: f32 = 8.0;
/// 3D 衰减下限，避免远处完全消失导致"以为没实现"。
pub const ATTEN_MIN: f32 = 0.02;

static ATTEN_REF: Mutex<f32> = Mutex::new(ATTEN_REF_DIST);

/// 设置 3D 衰减参考距离（米），范围 1..=256（越界夹紧，不静默）。
pub fn set_atten_ref_dist(v: f32) -> f32 {
    let v = v.clamp(1.0, 256.0);
    if let Ok(mut r) = ATTEN_REF.lock() {
        *r = v;
    }
    v
}

pub fn atten_ref_dist() -> f32 {
    ATTEN_REF.lock().map(|r| *r).unwrap_or(ATTEN_REF_DIST)
}

pub fn set_listener(x: f32, y: f32, z: f32) {
    if let Ok(mut l) = LISTENER.lock() {
        *l = [x, y, z];
    }
}

pub fn listener() -> [f32; 3] {
    LISTENER.lock().map(|l| *l).unwrap_or([0.0; 3])
}

/// 距离衰减（反平方，参考距离内不衰减）。
pub fn attenuation(dist: f32) -> f32 {
    let r = atten_ref_dist();
    if !dist.is_finite() || dist <= r {
        return 1.0;
    }
    let k = dist / r;
    (1.0 / (1.0 + k * k)).max(ATTEN_MIN)
}

/// 脚本 `sfx_play(name)` 的实现：解析名字（外部 .ogg 优先，其次 `.bf`）→ 解码（带缓存）→ 送混音器。
/// 返回 `true` 表示已开始播放；失败只打一行日志（避免每帧刷屏），并返回 `false`。
pub fn play_sfx(name: &str) -> bool {
    play_sfx_gain(name, 1.0)
}

/// 3D 版本：按发声点与听者的距离做反平方衰减（参考距离内不衰减）。
pub fn play_sfx_at(name: &str, x: f32, y: f32, z: f32) -> bool {
    let l = listener();
    let d = ((x - l[0]).powi(2) + (y - l[1]).powi(2) + (z - l[2]).powi(2)).sqrt();
    let gain = attenuation(d);
    let ok = play_sfx_gain(name, gain);
    if ok {
        eprintln!(
            "[audio] 3D 播放 name={name} pos=({x:.2},{y:.2},{z:.2}) listener=({:.2},{:.2},{:.2}) dist={d:.2}m gain={gain:.3}",
            l[0], l[1], l[2]
        );
    }
    ok
}

fn play_sfx_gain(name: &str, gain: f32) -> bool {
    static MISS_LOGGED: OnceLock<Mutex<std::collections::HashSet<String>>> = OnceLock::new();
    // 先查单文件 assets 包（asset_id/stem/相对路径双键），未命中再走 sfx 目录/.bf。
    let clip = match try_bundle_clip(&sfx_project_root(), name) {
        Some(c) => {
            eprintln!("[audio] clip={name} source=bundle");
            Ok(c)
        }
        None => match resolve(name) {
        Some(SfxSource::Ogg(p)) => clip_for(&p),
        Some(SfxSource::Bf(p)) => clip_from_bf(&p),
        None => {
            let seen = MISS_LOGGED.get_or_init(|| Mutex::new(Default::default()));
            let first = seen
                .lock()
                .map(|mut s| s.insert(name.to_string()))
                .unwrap_or(true);
            if first {
                let root = audio_root();
                eprintln!(
                    "[audio] 找不到音效 name={name}（外部根 {}；.bf 根 {:?}；stem 大小写不敏感）",
                    root.display(),
                    bf_audio_roots()
                );
            }
            return false;
        }
        },
    };
    let clip = match clip {
        Ok(c) => c,
        Err(err) => {
            eprintln!("[audio] 解码失败 name={name}: {err}");
            return false;
        }
    };
    match with_engine(|e| e.play(&clip, gain, false)) {
        Ok(Ok(())) => true,
        Ok(Err(err)) => {
            eprintln!("[audio] 播放失败 name={name}: {err}");
            false
        }
        Err(err) => {
            eprintln!("[audio] 无输出设备，跳过 name={name}: {err}");
            false
        }
    }
}

// ── 自检（BECF_AUDIO_TEST=<ogg>） ───────────────────────────────────────────

fn write_wav(path: &Path, clip: &Clip) -> Result<u64, String> {
    let mut f = File::create(path).map_err(|e| format!("建 wav 失败 {}: {e}", path.display()))?;
    let ch = clip.channels as u32;
    let rate = clip.sample_rate;
    let bits: u16 = 16;
    let block = ch * (bits as u32 / 8);
    let data_bytes = clip.samples.len() as u32 * 2;
    let mut hdr = Vec::with_capacity(44);
    hdr.extend_from_slice(b"RIFF");
    hdr.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    hdr.extend_from_slice(b"WAVEfmt ");
    hdr.extend_from_slice(&16u32.to_le_bytes());
    hdr.extend_from_slice(&1u16.to_le_bytes());
    hdr.extend_from_slice(&(ch as u16).to_le_bytes());
    hdr.extend_from_slice(&rate.to_le_bytes());
    hdr.extend_from_slice(&(rate * block).to_le_bytes());
    hdr.extend_from_slice(&(block as u16).to_le_bytes());
    hdr.extend_from_slice(&bits.to_le_bytes());
    hdr.extend_from_slice(b"data");
    hdr.extend_from_slice(&data_bytes.to_le_bytes());
    f.write_all(&hdr).map_err(|e| format!("写 wav 头失败: {e}"))?;
    let mut pcm = Vec::with_capacity(clip.samples.len() * 2);
    for s in &clip.samples {
        pcm.extend_from_slice(&((s.clamp(-1.0, 1.0) * 32767.0) as i16).to_le_bytes());
    }
    f.write_all(&pcm).map_err(|e| format!("写 wav 数据失败: {e}"))?;
    Ok(44 + data_bytes as u64)
}

/// 自检日志文件（`BECF_AUDIO_LOG`；未设时退到 exe 同目录/logs/audio-selftest.log）。
///
/// 为什么必须有文件：`becf.exe` 是 `windows_subsystem="windows"`，从终端启动没有控制台，
/// stdout/stderr 会被丢掉；靠重定向抓输出在 GUI 子系统下不可靠。
fn selftest_log_path() -> Option<&'static PathBuf> {
    static P: OnceLock<Option<PathBuf>> = OnceLock::new();
    P.get_or_init(|| {
        let p = std::env::var_os("BECF_AUDIO_LOG")
            .map(PathBuf::from)
            .or_else(|| {
                let exe = std::env::current_exe().ok()?;
                Some(exe.parent()?.join("logs").join("audio-selftest.log"))
            })?;
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        Some(p)
    })
    .as_ref()
}

/// 自检日志：同时进 stderr（有控制台时可见）和日志文件（无控制台时的唯一证据）。
fn selftest_log(line: &str) {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Some(p) = selftest_log_path() {
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
            use std::io::Write as _;
            let _ = writeln!(f, "t={stamp} {line}");
        }
    }
}

/// `atlog!`：格式化成一行，写 stderr + 日志文件。
macro_rules! atlog {
    ($($arg:tt)*) => {{
        let line = format!($($arg)*);
        eprintln!("{}", line);
        selftest_log(&line);
    }};
}

/// 自检：解码 → 建流 → 按 1.0 / 0.5 两档音量实播并统计 → 落一份 wav 供人耳复核。
/// 全部输出走 `atlog!`：stderr + `BECF_AUDIO_LOG`（GUI 子系统下 stdout 会被丢）。
pub fn selftest(path: &Path, wav_out: Option<&Path>) -> Result<(), String> {
    let t0 = Instant::now();
    // 支持两种输入：外部 .ogg 直读，或已烘焙的 AUD1 卷（.bf）——后者证明"段 → 解码 → 出声"整条链。
    let is_bf = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("bf"))
        .unwrap_or(false);
    let clip = if is_bf {
        let c = clip_from_bf(path)?;
        // clip_from_bf 返回 Arc；这里要 owned，拷一份（自检只在启动跑一次）
        Arc::try_unwrap(c).unwrap_or_else(|a| (*a).clone())
    } else {
        decode_ogg(path)?
    };
    let dec_ms = t0.elapsed().as_secs_f64() * 1000.0;
    atlog!(
        "[audio-test] decode ok file={} rate={} ch={} frames={} granule={} duration={:.3}s bytes={} ms={:.1}",
        path.display(),
        clip.sample_rate,
        clip.channels,
        clip.frames,
        clip.granule_frames.map(|v| v.to_string()).unwrap_or_else(|| "none".into()),
        clip.duration_secs(),
        clip.samples.len() * 4,
        dec_ms
    );
    if let Some(g) = clip.granule_frames {
        let d = (clip.frames as i64 - g as i64).abs();
        atlog!(
            "[audio-test] duration-check decoded_frames={} granule_frames={} delta={} -> {}",
            clip.frames,
            g,
            d,
            if d <= 4096 { "OK(<=4096 帧)" } else { "MISMATCH" }
        );
    }

    // 播放段整体放进 with_engine：结束后必须 shutdown()，否则音频线程在进程退出时被强拆，fail-fast。
    with_engine(|eng| -> Result<(), String> {
        atlog!(
            "[audio-test] device=\"{}\" rate={} ch={} format={}",
            eng.device_name, eng.out_rate, eng.out_channels, eng.sample_format
        );

        // 两档音量各放 600ms：用来验证音量线性（不应靠"听起来差不多"）
        let mut rms = [0f32; 2];
        for (i, vol) in [1.0f32, 0.5f32].into_iter().enumerate() {
            eng.stop_all();
            eng.stats(true);
            eng.play(&clip, vol, false)?;
            std::thread::sleep(Duration::from_millis(600));
            let s = eng.stats(false);
            rms[i] = s.rms;
            atlog!(
                "[audio-test] play volume={vol:.2} frames_written={} calls={} peak={:.4} rms={:.4} active={}",
                s.frames,
                s.calls,
                s.peak,
                s.rms,
                eng.active_voices()
            );
            if s.calls == 0 || s.peak <= 0.0005 {
                return Err(format!(
                    "音量 {vol} 未产生可测输出（calls={} peak={}）：设备链路不通",
                    s.calls, s.peak
                ));
            }
        }
        let ratio = if rms[0] > 0.0 { rms[1] / rms[0] } else { f32::NAN };
        atlog!(
            "[audio-test] volume-check rms1.0={:.4} rms0.5={:.4} ratio={:.3} -> {}",
            rms[0],
            rms[1],
            ratio,
            if (ratio - 0.5).abs() <= 0.02 { "OK" } else { "OFF" }
        );

        // 完整播一遍（真放声），并统计总写入帧是否覆盖整段时长
        eng.stop_all();
        eng.stats(true);
        let play_t0 = Instant::now();
        eng.play(&clip, 1.0, false)?;
        let want = clip.duration_secs().min(8.0);
        std::thread::sleep(Duration::from_secs_f64(want + 0.15));
        let s = eng.stats(false);
        let wall = play_t0.elapsed().as_secs_f64();
        atlog!(
            "[audio-test] full-play wall={:.3}s frames_written={} (≈{:.3}s @{}Hz) active={}",
            wall,
            s.frames,
            s.frames as f64 / eng.out_rate as f64,
            eng.out_rate,
            eng.active_voices()
        );
        eng.stop_all();
        Ok(())
    })??;

    if let Some(p) = wav_out {
        let n = write_wav(p, &clip)?;
        atlog!("[audio-test] wav out={} bytes={}", p.display(), n);
    }
    // 停流、释放 WASAPI，避免退出时 fail-fast（0xC0000602）
    let stopped = shutdown();
    atlog!("[audio-test] stream shutdown={stopped}");
    atlog!("[audio-test] RESULT=ok");
    Ok(())
}

/// `BECF_AUDIO_TEST` 环境变量入口：返回 `Some(exit_code)` 表示本轮只跑自检。
pub fn selftest_from_env() -> Option<i32> {
    let p = std::env::var_os("BECF_AUDIO_TEST")?;
    let path = PathBuf::from(p);
    let wav = std::env::var_os("BECF_AUDIO_WAV").map(PathBuf::from);
    match selftest(&path, wav.as_deref()) {
        Ok(()) => Some(0),
        Err(e) => {
            atlog!("[audio-test] RESULT=fail reason={e}");
            Some(3)
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// P0-AUDIO：场景 AudioSource / AudioListener 运行时（离线可测，设备可选）
// ─────────────────────────────────────────────────────────────────────────────

/// 离线混音采样率（与无头 `audio_play` 一致）。
pub const AUDIO_SR: u32 = 48_000;

/// 一条 AudioSource 的运行态 voice（不写场景）。
#[derive(Clone, Debug)]
pub struct SourceVoice {
    /// 归属实体（`so entity id`），用于 stop/pause 单条。
    pub entity: u64,
    pub clip: String,
    pub samples: Vec<f32>,
    pub channels: u16,
    pub src_rate: u32,
    /// 读取游标（源采样点，按 pitch 步进）。
    pub cursor: f64,
    pub gain: f32,
    pub pitch: f32,
    pub looping: bool,
    pub paused: bool,
    pub spatial_blend: f32,
    pub pos: [f32; 3],
    pub min_dist: f32,
    pub max_dist: f32,
    pub rolloff: u8,
}

impl SourceVoice {
    /// Unity 距离衰减：`rolloff` 0=Logarithmic 1=Linear 2=Inverse。
    pub fn attenuation(&self, listener: [f32; 3]) -> f32 {
        let d = ((self.pos[0] - listener[0]).powi(2)
            + (self.pos[1] - listener[1]).powi(2)
            + (self.pos[2] - listener[2]).powi(2))
        .sqrt()
        .max(self.min_dist.max(0.01));
        let max_d = self.max_dist.max(self.min_dist + 0.01);
        let lin = match self.rolloff {
            1 => ((max_d - d) / (max_d - self.min_dist.max(0.01))).clamp(0.0, 1.0),
            2 => (self.min_dist / d).clamp(0.0, 1.0),
            _ => (self.min_dist / d).clamp(0.0, 1.0),
        };
        1.0 + (lin - 1.0) * self.spatial_blend.clamp(0.0, 1.0)
    }
}

/// 音频运行时：voice 表 + 监听器。Stop 时整体丢弃（不写回 `.bscene`）。
#[derive(Clone, Debug)]
pub struct AudioRuntime {
    pub voices: Vec<SourceVoice>,
    /// 监听器位置（默认原点；场景里有 AudioListener 时取其实体位置）。
    pub listener: [f32; 3],
    /// 监听器音量（`AudioListener.volume`）。
    pub listener_volume: f32,
    /// 全局暂停。
    pub paused: bool,
    /// 离线统计。
    pub mixed_frames: u64,
}

impl Default for AudioRuntime {
    fn default() -> Self {
        Self {
            voices: Vec::new(),
            listener: [0.0; 3],
            listener_volume: 1.0,
            paused: false,
            mixed_frames: 0,
        }
    }
}

impl AudioRuntime {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn active(&self) -> usize {
        self.voices.iter().filter(|v| !v.paused).count()
    }

    /// 按实体上的 `AudioSource` 起一条 voice。
    ///
    /// `project_root` 是 clip 相对路径的解析根；只支持项目相对路径或绝对路径。
    pub fn play_entity(
        &mut self,
        world: &crate::entity::EntityWorld,
        id: crate::entity::EntityId,
        index: usize,
        project_root: &Path,
    ) -> Result<String, String> {
        let e = world.get(id).ok_or_else(|| format!("实体 {id:?} 不存在"))?;
        let src = e
            .audios
            .get(index)
            .ok_or_else(|| format!("实体「{}」没有第 {index} 个 AudioSource", e.name))?
            .clone();
        if src.clip.trim().is_empty() {
            return Err(format!(
                "实体「{}」AudioSource[{index}].clip 为空（先 set_component field=clip）",
                e.name
            ));
        }
        // 优先单文件 assets 包（PCM 双键），未命中回落开发态目录/asset.json。
        let clip = resolve_audio_clip(project_root, &src.clip)?;
        let gain = if src.mute { 0.0 } else { src.volume.clamp(0.0, 4.0) };
        self.voices.push(SourceVoice {
            entity: id.0,
            clip: src.clip.clone(),
            samples: clip.samples.clone(),
            channels: clip.channels,
            src_rate: clip.sample_rate,
            cursor: 0.0,
            gain,
            pitch: src.pitch.clamp(0.01, 3.0),
            looping: src.looping,
            paused: false,
            spatial_blend: src.spatial_blend.clamp(0.0, 1.0),
            pos: e.transform.pos,
            min_dist: src.min_dist.max(0.01),
            max_dist: src.max_dist.max(src.min_dist + 0.01),
            rolloff: src.rolloff_mode,
        });
        Ok(format!(
            "clip={} sr={} ch={} frames={} pitch={:.2} loop={}",
            src.clip, clip.sample_rate, clip.channels, clip.frames, src.pitch, src.looping
        ))
    }

    /// Play 进场：按 `play_on_awake` 起播；有 `AudioListener` 时同步监听器位置/音量。
    pub fn start_scene(&mut self, world: &crate::entity::EntityWorld, project_root: &Path) -> usize {
        self.voices.clear();
        let mut started = 0;
        let mut listener: Option<[f32; 3]> = None;
        let mut lv = 1.0;
        for e in &world.entities {
            if let Some(l) = e.listener {
                if l.enabled && listener.is_none() {
                    listener = Some(e.transform.pos);
                    lv = l.volume;
                }
            }
        }
        // Unity 默认：没有 AudioListener 时用主相机（场景唯一）当监听器。
        if listener.is_none() {
            if let Some(cam) = world.entities.iter().find(|e| e.cameras.iter().any(|c| c.main)) {
                listener = Some(cam.transform.pos);
            }
        }
        if let Some(l) = listener {
            self.listener = l;
        }
        self.listener_volume = lv;
        let mut audio_components = 0usize;
        let mut awake_candidates = 0usize;
        for e in &world.entities {
            for i in 0..e.audios.len() {
                audio_components += 1;
                let a = &e.audios[i];
                let poa = a.play_on_awake && a.enabled;
                if !poa {
                    continue;
                }
                awake_candidates += 1;
                match self.play_entity(world, e.id, i, project_root) {
                    Ok(_) => started += 1,
                    Err(err) => eprintln!(
                        "[audio] awake 起播失败 entity={} clip={} err={err}",
                        e.id.0, a.clip
                    ),
                }
            }
        }
        if audio_components > 0 {
            eprintln!(
                "[audio] start_scene entities={} audio_components={audio_components} awake={awake_candidates} started={started} root={}",
                world.entities.len(),
                project_root.display()
            );
        }
        started
    }

    /// 每帧把 AudioListener 与声源位置/参数同步到当前世界（相机跟随 + 移动声源）。
    ///
    /// * 监听器：优先启用的 `AudioListener` 实体；否则用传入的相机位置；
    ///   再否则用主相机实体。音量取 `AudioListener.volume`。
    /// * 声源：voice 位置跟随实体 Transform；音量/音高/循环/3D 衰减参数从
    ///   `AudioSource` 组件刷新。注意：已推给输出设备的 PCM 不会因 pitch/volume
    ///   变化自动重采样，运行期改参需重新 `push_to_device`（见该函数注释）。
    pub fn sync_from_world(
        &mut self,
        world: &crate::entity::EntityWorld,
        camera_eye: Option<[f32; 3]>,
    ) {
        let mut listener: Option<[f32; 3]> = None;
        let mut lv = 1.0f32;
        for e in &world.entities {
            if let Some(l) = e.listener {
                if l.enabled && listener.is_none() {
                    listener = Some(e.transform.pos);
                    lv = l.volume;
                }
            }
        }
        if listener.is_none() {
            if let Some(eye) = camera_eye {
                listener = Some(eye);
            } else if let Some(cam) = world
                .entities
                .iter()
                .find(|e| e.cameras.iter().any(|c| c.main))
            {
                listener = Some(cam.transform.pos);
            }
        }
        if let Some(p) = listener {
            self.listener = p;
        }
        self.listener_volume = lv.clamp(0.0, 4.0);

        for v in &mut self.voices {
            let Some(e) = world.get(crate::entity::EntityId(v.entity)) else {
                continue;
            };
            v.pos = e.transform.pos;
            // 与 play_entity 一致：取该实体第一个 AudioSource。
            if let Some(a) = e.audios.first() {
                v.gain = if a.mute {
                    0.0
                } else {
                    a.volume.clamp(0.0, 4.0)
                };
                v.pitch = a.pitch.clamp(0.01, 3.0);
                v.looping = a.looping;
                v.spatial_blend = a.spatial_blend.clamp(0.0, 1.0);
                v.min_dist = a.min_dist.max(0.01);
                v.max_dist = a.max_dist.max(a.min_dist + 0.01);
                v.rolloff = a.rolloff_mode;
            }
        }
    }

    /// 确定性诊断行：解码帧数/峰值/RMS/距离衰减（无录音设备也能取证）。
    pub fn diagnostics(&self) -> Vec<String> {
        self.voices
            .iter()
            .map(|v| {
                let frames = v.samples.len() / v.channels.max(1) as usize;
                let peak = v.samples.iter().fold(0.0f32, |m, s| m.max(s.abs()));
                let rms = (v.samples.iter().map(|s| s * s).sum::<f32>()
                    / v.samples.len().max(1) as f32)
                    .sqrt();
                let dist = ((v.pos[0] - self.listener[0]).powi(2)
                    + (v.pos[1] - self.listener[1]).powi(2)
                    + (v.pos[2] - self.listener[2]).powi(2))
                .sqrt();
                let atten = v.attenuation(self.listener);
                format!(
                    "entity={} clip={} frames={} sr={} ch={} peak={:.4} rms={:.4} pitch={:.2} loop={} dist={:.2}m atten={:.3} gain={:.3} listener=({:.2},{:.2},{:.2})",
                    v.entity,
                    v.clip,
                    frames,
                    v.src_rate,
                    v.channels,
                    peak,
                    rms,
                    v.pitch,
                    v.looping,
                    dist,
                    atten,
                    v.gain,
                    self.listener[0],
                    self.listener[1],
                    self.listener[2]
                )
            })
            .collect()
    }

    pub fn stop(&mut self) {
        self.voices.clear();
    }

    pub fn stop_entity(&mut self, id: crate::entity::EntityId) -> usize {
        let n = self.voices.len();
        self.voices.retain(|v| v.entity != id.0);
        n - self.voices.len()
    }

    pub fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
        for v in &mut self.voices {
            v.paused = paused;
        }
    }

    /// 离线混音 `seconds` 秒（单声道 48k，含 pitch 重采样、loop、3D 衰减、监听器音量）。
    pub fn mix(&mut self, seconds: f32) -> Vec<f32> {
        let n = (AUDIO_SR as f32 * seconds.max(0.0)) as usize;
        let mut out = vec![0.0f32; n];
        let master = self.listener_volume.clamp(0.0, 4.0);
        for v in &mut self.voices {
            if v.paused || v.samples.is_empty() {
                continue;
            }
            let atten = v.attenuation(self.listener);
            let step = v.pitch as f64 * v.src_rate as f64 / AUDIO_SR as f64;
            let ch = v.channels.max(1) as usize;
            for s in out.iter_mut() {
                let idx = v.cursor as usize;
                if idx >= v.samples.len() {
                    if v.looping {
                        v.cursor = 0.0;
                    } else {
                        break;
                    }
                }
                let i = (v.cursor as usize).min(v.samples.len() - 1);
                // 多声道取第一声道（离线单轨验收用；立体声 pan 见 GAP-AUDIO-03）
                let base = (i / ch) * ch;
                *s += v.samples[base] * v.gain * atten * master;
                v.cursor += step;
            }
        }
        for s in &mut out {
            *s = s.clamp(-1.0, 1.0);
        }
        self.mixed_frames += n as u64;
        out
    }

    /// 把当前所有在播 voice 推到输出设备（pitch 通过“有效采样率”交给设备重采样）。
    ///
    /// 之后运行期改 pitch 需要重新 push（见 GAP-AUDIO-02）；无设备时由调用方先 Err。
    pub fn push_to_device(&self, engine: &AudioEngine) -> Result<usize, String> {
        let mut n = 0;
        for v in self.voices.iter().filter(|v| !v.paused && !v.samples.is_empty()) {
            let atten = v.attenuation(self.listener);
            let gain = v.gain * atten * self.listener_volume.clamp(0.0, 4.0);
            let rate = (v.src_rate as f32 * v.pitch.max(0.01)) as u32;
            engine.enqueue_pcm(v.samples.clone(), v.channels, rate.max(1), gain, v.looping)?;
            n += 1;
        }
        Ok(n)
    }
    /// 离线渲染到 WAV（无设备也能验收）。
    pub fn render_wav(&mut self, examples: &mut Vec<Vec<f32>>, path: &Path) {
        let mixed: Vec<f32> = examples.drain(..).flat_map(|v| v).collect();
        let _ = write_wav_mono(path, &mixed, AUDIO_SR);
    }
}

#[cfg(test)]
mod audio_tests {
    use super::*;
    use crate::entity::{AudioComp, CameraComp, EntityKind, EntityWorld};

    /// 生成 0.1s 440Hz 方波 PCM16 WAV（单声道 8kHz）。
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

    #[test]
    fn wav_pcm16_decodes_with_expected_shape() {
        let bytes = tone_wav(8000, 100, 0.5);
        let clip = decode_wav_bytes(&bytes).expect("WAV 应能解");
        assert_eq!(clip.sample_rate, 8000);
        assert_eq!(clip.channels, 1);
        assert_eq!(clip.frames, 800, "0.1s@8k = 800 帧");
        assert!(clip.peak > 0.4, "峰值应接近 0.5，实际 {}", clip.peak);
        // 魔数分派：同一份字节走 decode_bytes 也要识别成 WAV
        assert!(decode_bytes(&bytes).is_ok());
    }

    #[test]
    fn unsupported_wav_returns_err_not_silence() {
        let mut bytes = tone_wav(8000, 10, 0.5);
        // 把 fmt 的 bits 改成 24（偏移：12+8+14 = 34）
        bytes[34] = 24;
        bytes[35] = 0;
        let e = match decode_wav_bytes(&bytes) { Ok(_) => panic!("24bit 不应解成功"), Err(e) => e };
        assert!(e.contains("不支持"), "必须报不支持：{e}");
    }

    fn world_with_source(play_on_awake: bool) -> (EntityWorld, crate::entity::EntityId) {
        let mut w = EntityWorld::new("audio_test");
        let id = w.insert("src", "Src", EntityKind::default());
        if let Some(e) = w.get_mut(id) {
            e.transform.pos = [10.0, 0.0, 0.0];
            let mut a = AudioComp::default();
            a.clip = "samples/tone.wav".to_string();
            a.play_on_awake = play_on_awake;
            a.spatial_blend = 1.0;
            a.min_dist = 1.0;
            a.max_dist = 50.0;
            e.audios.push(a);
        }
        (w, id)
    }

    fn write_tone(dir: &Path) -> PathBuf {
        std::fs::create_dir_all(dir.join("samples")).unwrap();
        let p = dir.join("samples/tone.wav");
        std::fs::write(&p, tone_wav(8000, 200, 0.5)).unwrap();
        p
    }

    #[test]
    fn volume_scales_output_peak() {
        let dir = std::env::temp_dir().join("becf_audio_vol");
        write_tone(&dir);
        let (w, id) = world_with_source(true);
        let mut rt = AudioRuntime::new();
        rt.listener = [0.0; 3];
        rt.play_entity(&w, id, 0, &dir).unwrap();
        rt.voices[0].spatial_blend = 0.0; // 关 3D，只看音量
        rt.voices[0].gain = 1.0;
        let loud = rt.mix(0.1);
        rt.voices[0].cursor = 0.0;
        rt.voices[0].gain = 0.5;
        let quiet = rt.mix(0.1);
        let pk = |v: &[f32]| v.iter().fold(0.0f32, |m, s| m.max(s.abs()));
        assert!(pk(&loud) > pk(&quiet) * 1.6, "音量 1.0 应明显大于 0.5");
    }

    #[test]
    fn pitch_shortens_playback() {
        let dir = std::env::temp_dir().join("becf_audio_pitch");
        write_tone(&dir);
        let (w, id) = world_with_source(true);
        let mut rt = AudioRuntime::new();
        rt.play_entity(&w, id, 0, &dir).unwrap();
        rt.voices[0].spatial_blend = 0.0;
        // pitch=1：0.2s 素材在 0.3s 窗口内前 0.2s 有声
        let a = rt.mix(0.3);
        rt.voices[0].cursor = 0.0;
        rt.voices[0].pitch = 2.0;
        let b = rt.mix(0.3);
        let nonzero = |v: &[f32]| v.iter().filter(|s| s.abs() > 1e-4).count();
        assert!(nonzero(&a) > nonzero(&b), "pitch=2 应更早放完");
    }

    #[test]
    fn looping_keeps_energy_to_the_end() {
        let dir = std::env::temp_dir().join("becf_audio_loop");
        write_tone(&dir);
        let (w, id) = world_with_source(true);
        let mut rt = AudioRuntime::new();
        rt.play_entity(&w, id, 0, &dir).unwrap();
        rt.voices[0].spatial_blend = 0.0;
        rt.voices[0].looping = true;
        let buf = rt.mix(0.5); // 素材 0.2s，循环后 0.5s 仍有声
        let tail = &buf[buf.len() - 2400..];
        let peak = tail.iter().fold(0.0f32, |m, s| m.max(s.abs()));
        assert!(peak > 0.1, "循环应有尾部能量，实际 {peak}");
    }

    #[test]
    fn distance_attenuates_3d_source() {
        let dir = std::env::temp_dir().join("becf_audio_3d");
        write_tone(&dir);
        let (w, id) = world_with_source(true);
        let mut rt = AudioRuntime::new();
        rt.play_entity(&w, id, 0, &dir).unwrap();
        // 源在 x=10，监听器原点：linear rolloff，min 1 max 50 → 衰减 ≈ (50-10)/49
        let near = {
            rt.listener = [10.0, 0.0, 0.0];
            rt.voices[0].cursor = 0.0;
            rt.mix(0.1).iter().fold(0.0f32, |m, s| m.max(s.abs()))
        };
        let far = {
            rt.listener = [0.0, 0.0, 0.0];
            rt.voices[0].cursor = 0.0;
            rt.mix(0.1).iter().fold(0.0f32, |m, s| m.max(s.abs()))
        };
        assert!(near > far * 1.5, "近场应明显大于远场：near={near} far={far}");
    }

    #[test]
    fn play_on_awake_controls_start_and_stop_rolls_back() {
        let dir = std::env::temp_dir().join("becf_audio_poa");
        write_tone(&dir);
        let (w1, _) = world_with_source(true);
        let mut rt = AudioRuntime::new();
        assert_eq!(rt.start_scene(&w1, &dir), 1, "play_on_awake=true 应起播");
        rt.stop();
        assert_eq!(rt.voices.len(), 0, "stop 后 voice 清空");
        assert_eq!(w1.get(w1.by_scene_id("src").unwrap()).unwrap().audios.len(), 1, "场景数据不受影响");
        let (w2, _) = world_with_source(false);
        let mut rt2 = AudioRuntime::new();
        assert_eq!(rt2.start_scene(&w2, &dir), 0, "play_on_awake=false 不起播");
    }

    #[test]
    fn listener_follows_camera_and_voice_tracks_entity() {
        let dir = std::env::temp_dir().join("becf_audio_sync");
        write_tone(&dir);
        let mut w = EntityWorld::new("audio_sync");
        let src = w.insert("Src", "Src", EntityKind::default());
        if let Some(e) = w.get_mut(src) {
            e.transform.pos = [10.0, 0.0, 0.0];
            let mut a = AudioComp::default();
            a.clip = "samples/tone.wav".to_string();
            a.play_on_awake = true;
            a.spatial_blend = 1.0;
            a.min_dist = 1.0;
            a.max_dist = 50.0;
            a.rolloff_mode = 1; // Linear：(50-d)/(50-1)
            e.audios.push(a);
        }
        let cam = w.insert("Cam", "Cam", EntityKind::default());
        if let Some(e) = w.get_mut(cam) {
            e.transform.pos = [0.0, 0.0, 0.0];
            let mut c = CameraComp::default();
            c.main = true;
            e.cameras.push(c);
        }

        let mut rt = AudioRuntime::new();
        assert_eq!(rt.start_scene(&w, &dir), 1);
        assert_eq!(rt.listener, [0.0, 0.0, 0.0], "无 AudioListener 时用主相机");

        // 相机移动到声源旁（x=10），监听器应跟随。
        rt.sync_from_world(&w, Some([10.0, 0.0, 0.0]));
        assert_eq!(rt.listener, [10.0, 0.0, 0.0]);

        // 声源实体移动到 x=20，voice 位置应同步。
        if let Some(e) = w.get_mut(src) {
            e.transform.pos = [20.0, 0.0, 0.0];
        }
        rt.sync_from_world(&w, Some([10.0, 0.0, 0.0]));
        assert_eq!(rt.voices[0].pos, [20.0, 0.0, 0.0]);

        let diag = rt.diagnostics();
        assert_eq!(diag.len(), 1);
        assert!(diag[0].contains("frames=") && diag[0].contains("atten="));
        eprintln!("[audio-evidence] {}", diag[0]);
        // d=10、linear rolloff(min1,max50)：(50-10)/49 ≈ 0.816。
        let atten = rt.voices[0].attenuation(rt.listener);
        eprintln!("[audio-evidence] listener={:?} source_pos={:?} dist=10.0 atten={atten:.4}", rt.listener, rt.voices[0].pos);
        assert!(
            atten > 0.7 && atten <= 1.0,
            "10m 处线性衰减应在 0.7~1.0，实际 {atten}"
        );
    }

    #[test]
    fn resolve_audio_clip_prefers_single_bundle_after_dir_deleted() {
        use becf_assets::audio_bundle::{encode_bundle, BundleInput};
        let dir = std::env::temp_dir().join("becf_audio_bundle_resolve");
        let _ = std::fs::remove_dir_all(&dir);
        let audio_dir = dir.join("assets/audio/sfx_shoot");
        std::fs::create_dir_all(&audio_dir).unwrap();
        let wav = audio_dir.join("sfx_shoot.wav");
        std::fs::write(&wav, tone_wav(48_000, 100, 0.5)).unwrap();

        // 打包成 assets/assets 单文件（assets 仍是模型目录，故包放其内部）。
        let bytes = std::fs::read(&wav).unwrap();
        let mut input = BundleInput::new("assets/audio/sfx_shoot/sfx_shoot.wav", bytes);
        input.asset_id = Some("sfx_shoot".to_string());
        input.volume = 0.5;
        let bundle = encode_bundle(&[input]).unwrap();
        let assets_dir = dir.join("assets");
        std::fs::create_dir_all(&assets_dir).unwrap();
        std::fs::write(assets_dir.join("assets"), &bundle).unwrap();

        // 删除整个开发态音频目录：运行期只能靠单文件 bundle。
        std::fs::remove_dir_all(dir.join("assets/audio")).unwrap();
        assert!(!wav.exists());

        // 项目相对路径命中（source=bundle 日志由实现打印）。
        let clip =
            resolve_audio_clip(&dir, "assets/audio/sfx_shoot/sfx_shoot.wav").unwrap();
        assert_eq!(clip.sample_rate, 48_000);
        assert_eq!(clip.channels, 1);
        assert!(!clip.samples.is_empty());

        // asset_id / stem 第二键同样命中。
        let by_id = resolve_audio_clip(&dir, "sfx_shoot").unwrap();
        assert_eq!(by_id.frames, clip.frames);

        // 查不到的音频显式失败，不返回静音。
        assert!(resolve_audio_clip(&dir, "assets/audio/missing.wav").is_err());
    }

    #[test]
    fn offline_render_writes_valid_wav() {
        let dir = std::env::temp_dir().join("becf_audio_render");
        write_tone(&dir);
        let (w, id) = world_with_source(true);
        let mut rt = AudioRuntime::new();
        rt.play_entity(&w, id, 0, &dir).unwrap();
        let mixed = rt.mix(0.2);
        let out = dir.join("out.wav");
        write_wav_mono(&out, &mixed, AUDIO_SR).expect("写 WAV");
        let bytes = std::fs::read(&out).unwrap();
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(&bytes[8..12], b"WAVE");
        let back = decode_wav_bytes(&bytes).expect("自产 WAV 应能回读");
        assert_eq!(back.sample_rate, AUDIO_SR);
        assert_eq!(back.frames, mixed.len() as u64);
        let _ = std::fs::remove_file(&out);
    }
}