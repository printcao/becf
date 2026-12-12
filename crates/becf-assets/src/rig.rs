//! 骨骼骨架（SKN1）与动画剪辑（ANM1）段的二进制编解码。
//!
//! 这是 M1 蒙皮/动画真能力的资产层：GLB 的 `skins[].joints`、
//! `inverseBindMatrices`、节点局部 TRS，以及 `animations[].channels/samplers`
//! 被烘焙成独立的 BF `Anim(3)` 段（按名称前缀 `skin/`、`anim/` 区分），
//! 不改动既有 MFP1 几何段与纹理段。
//!
//! 所有整数小端；f32 IEEE754。矩阵统一为 glTF 列主序 16 f32
//! （`m[col*4+row]`），与 [`crate::model`] 之外的 GLB 原始数据一致。
//!
//! SKN1 布局：
//! ```text
//! magic "SKN1" u32, version u32=1, joint_count u32
//! per joint:
//!   name_len u32 + name UTF-8
//!   parent i32（-1=根）
//!   translation 3 f32, rotation 4 f32(x,y,z,w), scale 3 f32
//!   inverse_bind 16 f32（列主序；无 IBM 时为单位阵）
//! ```
//!
//! ANM1 布局（一个段可含多个 clip；烘焙器通常每 clip 一个段）：
//! ```text
//! magic "ANM1" u32, version u32=1, clip_count u32
//! per clip:
//!   name_len+name, duration f32, channel_count u32
//!   per channel:
//!     joint u32（SKN1 关节下标）, path u8(0=T,1=R,2=S),
//!     interpolation u8(0=LINEAR,1=STEP),
//!     time_count u32 + times f32[],
//!     value_count u32 + values f32[]（T/S 每关键帧 3，R 每关键帧 4）
//! ```

use crate::{AssetError, Result};

pub const SKN_MAGIC: &[u8; 4] = b"SKN1";
pub const ANM_MAGIC: &[u8; 4] = b"ANM1";
pub const RIG_VERSION: u32 = 1;

/// 一个关节（节点）的绑定局部变换与逆绑定矩阵。
#[derive(Clone, Debug)]
pub struct Joint {
    pub name: String,
    /// 父关节下标；根为 -1。
    pub parent: i32,
    pub translation: [f32; 3],
    /// 四元数 xyzw。
    pub rotation: [f32; 4],
    pub scale: [f32; 3],
    /// 列主序 4x4 inverseBindMatrix；无 IBM 时为单位阵。
    pub ibm: [f32; 16],
}

impl Default for Joint {
    fn default() -> Self {
        Self {
            name: String::new(),
            parent: -1,
            translation: [0.0; 3],
            rotation: [0.0, 0.0, 0.0, 1.0],
            scale: [1.0; 3],
            ibm: identity4(),
        }
    }
}

/// 一套骨架（通常对应一个 skin）。
#[derive(Clone, Debug, Default)]
pub struct Rig {
    pub joints: Vec<Joint>,
}

impl Rig {
    pub fn joint_index(&self, name: &str) -> Option<usize> {
        self.joints.iter().position(|j| j.name == name)
    }
}

/// 动画通道作用的局部属性。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnimPath {
    Translation = 0,
    Rotation = 1,
    Scale = 2,
}

impl AnimPath {
    fn from_u8(v: u8) -> Result<Self> {
        match v {
            0 => Ok(AnimPath::Translation),
            1 => Ok(AnimPath::Rotation),
            2 => Ok(AnimPath::Scale),
            _ => Err(AssetError::Format(format!("未知动画 path 枚举 {v}"))),
        }
    }
    fn components(self) -> usize {
        match self {
            AnimPath::Translation => 3,
            AnimPath::Rotation => 4,
            AnimPath::Scale => 3,
        }
    }
}

/// 关键帧插值。当前烘焙器只产出 LINEAR/STEP（GLB 实测均为 LINEAR）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Interpolation {
    Linear = 0,
    Step = 1,
}

impl Interpolation {
    fn from_u8(v: u8) -> Result<Self> {
        match v {
            0 => Ok(Interpolation::Linear),
            1 => Ok(Interpolation::Step),
            _ => Err(AssetError::Unsupported(format!(
                "动画插值枚举 {v}（CUBICSPLINE 暂不支持，需在烘焙层显式跳过/转换）"
            ))),
        }
    }
}

/// 一条动画通道：对某关节的 T/R/S 关键帧。
#[derive(Clone, Debug)]
pub struct AnimChannel {
    pub joint: u32,
    pub path: AnimPath,
    pub interpolation: Interpolation,
    pub times: Vec<f32>,
    /// 每关键帧 `path.components()` 个 f32。
    pub values: Vec<f32>,
}

impl AnimChannel {
    pub fn key_count(&self) -> usize {
        self.times.len()
    }
}

/// 一个动画剪辑（clip）。
#[derive(Clone, Debug)]
pub struct AnimClip {
    pub name: String,
    pub duration: f32,
    pub channels: Vec<AnimChannel>,
}

impl AnimClip {
    /// 循环播放时把时间折叠到 [0,duration)。duration<=0 时返回 0。
    pub fn wrap_time(&self, t: f32, looped: bool) -> f32 {
        if self.duration <= 0.0 {
            return 0.0;
        }
        if looped {
            let m = t % self.duration;
            if m < 0.0 {
                m + self.duration
            } else {
                m
            }
        } else {
            t.clamp(0.0, self.duration)
        }
    }
}

/// 编码骨架为 SKN1 负载。
pub fn encode_rig(rig: &Rig) -> Vec<u8> {
    let mut w = Writer::new();
    w.bytes(SKN_MAGIC);
    w.u32(RIG_VERSION);
    w.u32(rig.joints.len() as u32);
    for j in &rig.joints {
        w.string(&j.name);
        w.i32(j.parent);
        for v in j.translation {
            w.f32(v);
        }
        for v in j.rotation {
            w.f32(v);
        }
        for v in j.scale {
            w.f32(v);
        }
        for v in j.ibm {
            w.f32(v);
        }
    }
    w.into_bytes()
}

/// 解码 SKN1 负载。
pub fn decode_rig(payload: &[u8]) -> Result<Rig> {
    let mut r = Reader::new(payload);
    let magic = r.take(4)?;
    if magic != SKN_MAGIC {
        return Err(AssetError::Format(format!(
            "SKN1 魔数错误：{magic:?}"
        )));
    }
    let version = r.u32()?;
    if version != RIG_VERSION {
        return Err(AssetError::Format(format!(
            "SKN1 版本 {version} 不支持（期望 {RIG_VERSION}）"
        )));
    }
    let n = r.u32()? as usize;
    let mut joints = Vec::with_capacity(n);
    for _ in 0..n {
        let name = r.string()?;
        let parent = r.i32()?;
        let mut translation = [0.0; 3];
        for x in &mut translation {
            *x = r.f32()?;
        }
        let mut rotation = [0.0, 0.0, 0.0, 1.0];
        for x in &mut rotation {
            *x = r.f32()?;
        }
        let mut scale = [1.0; 3];
        for x in &mut scale {
            *x = r.f32()?;
        }
        let mut ibm = identity4();
        for x in &mut ibm {
            *x = r.f32()?;
        }
        joints.push(Joint {
            name,
            parent,
            translation,
            rotation,
            scale,
            ibm,
        });
    }
    Ok(Rig { joints })
}

/// 编码多个剪辑为 ANM1 负载。
pub fn encode_clips(clips: &[AnimClip]) -> Vec<u8> {
    let mut w = Writer::new();
    w.bytes(ANM_MAGIC);
    w.u32(RIG_VERSION);
    w.u32(clips.len() as u32);
    for c in clips {
        w.string(&c.name);
        w.f32(c.duration);
        w.u32(c.channels.len() as u32);
        for ch in &c.channels {
            w.u32(ch.joint);
            w.u8(ch.path as u8);
            w.u8(ch.interpolation as u8);
            w.u32(ch.times.len() as u32);
            for t in &ch.times {
                w.f32(*t);
            }
            w.u32(ch.values.len() as u32);
            for v in &ch.values {
                w.f32(*v);
            }
        }
    }
    w.into_bytes()
}

/// 解码 ANM1 负载（可含多个 clip）。
pub fn decode_clips(payload: &[u8]) -> Result<Vec<AnimClip>> {
    let mut r = Reader::new(payload);
    let magic = r.take(4)?;
    if magic != ANM_MAGIC {
        return Err(AssetError::Format(format!(
            "ANM1 魔数错误：{magic:?}"
        )));
    }
    let version = r.u32()?;
    if version != RIG_VERSION {
        return Err(AssetError::Format(format!(
            "ANM1 版本 {version} 不支持（期望 {RIG_VERSION}）"
        )));
    }
    let clip_n = r.u32()? as usize;
    let mut clips = Vec::with_capacity(clip_n);
    for _ in 0..clip_n {
        let name = r.string()?;
        let duration = r.f32()?;
        let ch_n = r.u32()? as usize;
        let mut channels = Vec::with_capacity(ch_n);
        for _ in 0..ch_n {
            let joint = r.u32()?;
            let path = AnimPath::from_u8(r.u8()?)?;
            let interpolation = Interpolation::from_u8(r.u8()?)?;
            let t_n = r.u32()? as usize;
            let mut times = Vec::with_capacity(t_n);
            for _ in 0..t_n {
                times.push(r.f32()?);
            }
            let v_n = r.u32()? as usize;
            let mut values = Vec::with_capacity(v_n);
            for _ in 0..v_n {
                values.push(r.f32()?);
            }
            // 校验值数量与关键帧数/分量一致（严格，不静默截断）。
            let expect = t_n * path.components();
            if values.len() != expect {
                return Err(AssetError::Format(format!(
                    "clip `{name}` 通道 joint={joint} path={path:?}：values {} 与 times {t_n}×{}={expect} 不符",
                    values.len(),
                    path.components()
                )));
            }
            channels.push(AnimChannel {
                joint,
                path,
                interpolation,
                times,
                values,
            });
        }
        clips.push(AnimClip {
            name,
            duration,
            channels,
        });
    }
    Ok(clips)
}

fn identity4() -> [f32; 16] {
    // 列主序单位阵。
    [
        1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
    ]
}

// ---------------- 小端读写器 ----------------

struct Writer {
    buf: Vec<u8>,
}
impl Writer {
    fn new() -> Self {
        Self { buf: Vec::new() }
    }
    fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }
    fn i32(&mut self, v: i32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    fn f32(&mut self, v: f32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    fn bytes(&mut self, b: &[u8]) {
        self.buf.extend_from_slice(b);
    }
    fn string(&mut self, s: &str) {
        self.u32(s.len() as u32);
        self.bytes(s.as_bytes());
    }
    fn into_bytes(self) -> Vec<u8> {
        self.buf
    }
}

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}
impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| AssetError::Format("读取长度溢出".into()))?;
        if end > self.buf.len() {
            return Err(AssetError::Format(format!(
                "SKN/ANM 负载截断：需要 {n}B，剩余 {}B（pos={}）",
                self.buf.len().saturating_sub(self.pos),
                self.pos
            )));
        }
        let out = &self.buf[self.pos..end];
        self.pos = end;
        Ok(out)
    }
    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn i32(&mut self) -> Result<i32> {
        let b = self.take(4)?;
        Ok(i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn u32(&mut self) -> Result<u32> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn f32(&mut self) -> Result<f32> {
        let b = self.take(4)?;
        Ok(f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn string(&mut self) -> Result<String> {
        let len = self.u32()? as usize;
        let b = self.take(len)?;
        String::from_utf8(b.to_vec())
            .map_err(|e| AssetError::Format(format!("字符串非 UTF-8: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_rig() -> Rig {
        Rig {
            joints: vec![
                Joint {
                    name: "Root".into(),
                    parent: -1,
                    translation: [0.0, 0.887, 0.0],
                    ..Default::default()
                },
                Joint {
                    name: "Spine".into(),
                    parent: 0,
                    translation: [0.0, 0.1, 0.0],
                    ..Default::default()
                },
            ],
        }
    }

    #[test]
    fn skn_roundtrip() {
        let rig = sample_rig();
        let bytes = encode_rig(&rig);
        let dec = decode_rig(&bytes).unwrap();
        assert_eq!(dec.joints.len(), 2);
        assert_eq!(dec.joints[0].name, "Root");
        assert_eq!(dec.joints[0].parent, -1);
        assert!((dec.joints[0].translation[1] - 0.887).abs() < 1e-6);
        assert_eq!(dec.joints[1].parent, 0);
        assert_eq!(dec.joints[1].ibm[0], 1.0);
    }

    #[test]
    fn anm_roundtrip_and_duration_wrap() {
        let clip = AnimClip {
            name: "Idle_Loop".into(),
            duration: 2.5,
            channels: vec![AnimChannel {
                joint: 1,
                path: AnimPath::Rotation,
                interpolation: Interpolation::Linear,
                times: vec![0.0, 1.25, 2.5],
                values: vec![0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0],
            }],
        };
        let bytes = encode_clips(&[clip.clone()]);
        let dec = decode_clips(&bytes).unwrap();
        assert_eq!(dec.len(), 1);
        assert_eq!(dec[0].name, "Idle_Loop");
        assert!((dec[0].duration - 2.5).abs() < 1e-6);
        assert_eq!(dec[0].channels[0].values.len(), 12);
        assert!((clip.wrap_time(3.0, true) - 0.5).abs() < 1e-6);
        assert!((clip.wrap_time(9.0, false) - 2.5).abs() < 1e-6);
    }

    #[test]
    fn anm_rejects_value_count_mismatch() {
        let clip = AnimClip {
            name: "bad".into(),
            duration: 1.0,
            channels: vec![AnimChannel {
                joint: 0,
                path: AnimPath::Translation,
                interpolation: Interpolation::Linear,
                times: vec![0.0, 1.0],
                values: vec![0.0, 0.0], // 应为 6
            }],
        };
        assert!(decode_clips(&encode_clips(&[clip])).is_err());
    }
}
