//! 引擎侧稳定蒙皮/动画运行时 API。
//!
//! 纯函数内核在 `becf_assets::skin` 与 `modelflowpoint::runtime`；本模块只增加
//! 可被 `scene_runtime` / `editor_render` 直接持有和调用的状态封装：
//!
//! ```text
//! SKN1 bytes ──decode_rig──▶ Rig
//! ANM1 bytes ──decode_clips─▶ Vec<AnimClip>
//! SkinRuntime::update(dt)
//!   └─ skin_pose(rig, selected_clip, time)
//!        └─ deform_positions/normals
//! ```
//!
//! 不依赖旧 majo Scene/RuntimeVolume，也不要求编辑器渲染器立即改造。
//! 渲染集成点见 `docs/验收/model-skin-anim-20261213/报告.md`。

use becf_assets::{
    anim_sample as core_anim_sample, decode_clips, decode_rig,
    deform_normals as core_deform_normals, deform_positions as core_deform_positions,
    skin_pose as core_skin_pose, AnimClip, Rig, SkinWeight,
};

/// 采样局部 TRS；`clip=None` 为 bind pose。
pub fn anim_sample(rig: &Rig, clip: Option<&AnimClip>, t: f32) -> Vec<[f32; 10]> {
    core_anim_sample(rig, clip, t)
}

/// 计算每关节蒙皮矩阵 `G·IBM`。
pub fn skin_pose(rig: &Rig, clip: Option<&AnimClip>, t: f32) -> Vec<[f32; 16]> {
    core_skin_pose(rig, clip, t)
}

/// 变形位置；空权重或长度不匹配时原样返回。
pub fn deform_positions(
    positions: &[[f32; 3]],
    skins: &[SkinWeight],
    matrices: &[[f32; 16]],
) -> Vec<[f32; 3]> {
    core_deform_positions(positions, skins, matrices)
}

/// 变形法线。
pub fn deform_normals(
    normals: &[[f32; 3]],
    skins: &[SkinWeight],
    matrices: &[[f32; 16]],
) -> Vec<[f32; 3]> {
    core_deform_normals(normals, skins, matrices)
}

/// 单个可绘制网格的蒙皮输入/输出。
#[derive(Clone, Debug, Default)]
pub struct SkinnedMesh {
    pub positions: Vec<[f32; 3]>,
    pub normals: Vec<[f32; 3]>,
    pub skins: Vec<SkinWeight>,
}

impl SkinnedMesh {
    pub fn new(
        positions: Vec<[f32; 3]>,
        normals: Vec<[f32; 3]>,
        skins: Vec<SkinWeight>,
    ) -> Self {
        Self {
            positions,
            normals,
            skins,
        }
    }

    /// 使用当前矩阵变形；无有效权重时返回原始顶点。
    pub fn deform(&self, matrices: &[[f32; 16]]) -> (Vec<[f32; 3]>, Vec<[f32; 3]>) {
        (
            deform_positions(&self.positions, &self.skins, matrices),
            deform_normals(&self.normals, &self.skins, matrices),
        )
    }
}

/// 一个角色/模型实例的动画播放状态。
#[derive(Clone, Debug)]
pub struct SkinRuntime {
    rig: Rig,
    clips: Vec<AnimClip>,
    selected: Option<usize>,
    time: f32,
    playing: bool,
    speed: f32,
    looped: bool,
}

impl SkinRuntime {
    pub fn new(rig: Rig) -> Self {
        Self {
            rig,
            clips: Vec::new(),
            selected: None,
            time: 0.0,
            playing: false,
            speed: 1.0,
            looped: true,
        }
    }

    /// 从 SKN1 字节构造；失败返回可读错误，不 panic。
    pub fn from_skin_bytes(skin_bytes: &[u8]) -> Result<Self, String> {
        let rig = decode_rig(skin_bytes).map_err(|e| format!("SKN1 decode: {e}"))?;
        Ok(Self::new(rig))
    }

    /// 追加一个已解码剪辑；返回剪辑在内部列表中的下标。
    pub fn add_clip(&mut self, clip: AnimClip) -> usize {
        let index = self.clips.len();
        self.clips.push(clip);
        if self.selected.is_none() {
            self.selected = Some(index);
        }
        index
    }

    /// 追加一个 ANM1 剪辑段；返回剪辑在内部列表中的下标。
    pub fn load_clip_bytes(&mut self, anm_bytes: &[u8]) -> Result<usize, String> {
        let mut clips = decode_clips(anm_bytes).map_err(|e| format!("ANM1 decode: {e}"))?;
        if clips.is_empty() {
            return Err("ANM1 中没有剪辑".into());
        }
        let first = self.clips.len();
        for clip in clips.drain(..) {
            self.add_clip(clip);
        }
        Ok(first)
    }

    pub fn rig(&self) -> &Rig {
        &self.rig
    }

    pub fn clips(&self) -> &[AnimClip] {
        &self.clips
    }

    pub fn clip_names(&self) -> Vec<String> {
        self.clips.iter().map(|c| c.name.clone()).collect()
    }

    pub fn selected_clip(&self) -> Option<&AnimClip> {
        self.selected.and_then(|i| self.clips.get(i))
    }

    pub fn selected_index(&self) -> Option<usize> {
        self.selected
    }

    pub fn select_clip(&mut self, name: &str) -> bool {
        if let Some(i) = self.clips.iter().position(|c| c.name == name) {
            self.selected = Some(i);
            self.time = 0.0;
            true
        } else {
            false
        }
    }

    pub fn select_index(&mut self, index: usize) -> bool {
        if index < self.clips.len() {
            self.selected = Some(index);
            self.time = 0.0;
            true
        } else {
            false
        }
    }

    pub fn set_time(&mut self, time: f32) {
        self.time = time.max(0.0);
    }

    pub fn time(&self) -> f32 {
        self.time
    }

    pub fn set_playing(&mut self, playing: bool) {
        self.playing = playing;
    }

    pub fn is_playing(&self) -> bool {
        self.playing
    }

    pub fn set_speed(&mut self, speed: f32) {
        if speed.is_finite() && speed >= 0.0 {
            self.speed = speed;
        }
    }

    pub fn set_looped(&mut self, looped: bool) {
        self.looped = looped;
    }

    /// 推进时间；非循环剪辑到达末尾后停止。
    pub fn update(&mut self, dt_seconds: f32) {
        if !self.playing || dt_seconds <= 0.0 {
            return;
        }
        let Some(clip) = self.selected_clip() else {
            return;
        };
        let duration = clip.duration;
        if duration <= 0.0 {
            return;
        }
        let next = self.time + dt_seconds * self.speed;
        if self.looped {
            self.time = next % duration;
        } else if next >= duration {
            self.time = duration;
            self.playing = false;
        } else {
            self.time = next;
        }
    }

    /// 当前时间的局部 TRS。
    pub fn sample_local(&self) -> Vec<[f32; 10]> {
        let clip = self.selected_clip();
        let t = clip
            .map(|c| c.wrap_time(self.time, self.looped))
            .unwrap_or(self.time);
        anim_sample(&self.rig, clip, t)
    }

    /// 当前时间的蒙皮矩阵。
    pub fn pose_matrices(&self) -> Vec<[f32; 16]> {
        let clip = self.selected_clip();
        let t = clip
            .map(|c| c.wrap_time(self.time, self.looped))
            .unwrap_or(self.time);
        skin_pose(&self.rig, clip, t)
    }

    /// 变形一个网格；渲染器可在提交 GPU 前调用。
    pub fn deform_mesh(&self, mesh: &SkinnedMesh) -> (Vec<[f32; 3]>, Vec<[f32; 3]>) {
        let matrices = self.pose_matrices();
        mesh.deform(&matrices)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use becf_assets::{AnimChannel, AnimPath, Interpolation, Joint};

    fn runtime_with_rotation() -> SkinRuntime {
        let rig = Rig {
            joints: vec![Joint {
                name: "bone".into(),
                parent: -1,
                translation: [0.0; 3],
                rotation: [0.0, 0.0, 0.0, 1.0],
                scale: [1.0; 3],
                ibm: becf_assets::identity4(),
            }],
        };
        let mut rt = SkinRuntime::new(rig);
        let clip = AnimClip {
            name: "turn".into(),
            duration: 1.0,
            channels: vec![AnimChannel {
                joint: 0,
                path: AnimPath::Translation,
                interpolation: Interpolation::Linear,
                times: vec![0.0, 1.0],
                values: vec![0.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            }],
        };
        rt.clips.push(clip);
        rt.selected = Some(0);
        rt
    }

    #[test]
    fn runtime_advances_and_deforms() {
        let mut rt = runtime_with_rotation();
        rt.set_playing(true);
        rt.update(0.5);
        assert!((rt.time() - 0.5).abs() < 1e-6);
        let mesh = SkinnedMesh::new(
            vec![[0.0, 0.0, 0.0]],
            vec![[0.0, 1.0, 0.0]],
            vec![SkinWeight {
                joints: [0, 0, 0, 0],
                weights: [1.0, 0.0, 0.0, 0.0],
            }],
        );
        let (positions, _) = rt.deform_mesh(&mesh);
        assert!((positions[0][0] - 0.5).abs() < 1e-5);
    }

    #[test]
    fn runtime_loops_and_stops_at_end() {
        let mut rt = runtime_with_rotation();
        rt.set_playing(true);
        rt.update(1.2);
        assert!(rt.time() < 1.0);
        rt.set_looped(false);
        rt.set_time(0.9);
        rt.update(0.2);
        assert!((rt.time() - 1.0).abs() < 1e-6);
        assert!(!rt.is_playing());
    }

    #[test]
    fn skn1_anm1_bytes_roundtrip_through_runtime() {
        let rig = runtime_with_rotation().rig.clone();
        let skin = becf_assets::encode_rig(&rig);
        let mut rt = SkinRuntime::from_skin_bytes(&skin).unwrap();
        let clip = AnimClip {
            name: "idle".into(),
            duration: 0.5,
            channels: Vec::new(),
        };
        let anm = becf_assets::encode_clips(std::slice::from_ref(&clip));
        // 空 channel 的 clip 仍可解码；load_clip_bytes 只拒绝空剪辑列表。
        assert!(rt.load_clip_bytes(&anm).is_ok());
        assert_eq!(rt.clip_names(), vec!["idle"]);
    }
}
