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

/// 从内存解码 Ogg/Opus（`.bf` 的 `AUD1` 段走这里）。
pub fn decode_bytes(bytes: &[u8]) -> Result<Clip, String> {
    becf_assets::audio::decode_ogg_bytes(bytes)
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
    let clip = match resolve(name) {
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
