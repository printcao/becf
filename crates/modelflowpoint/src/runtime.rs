//! modelflowpoint 纯函数蒙皮/动画入口。
//!
//! 这里不持有 Scene、不读项目文件、不依赖旧 majo `model_runtime`；
//! 所有输入均为已解码的 [`Rig`] / [`AnimClip`] / 顶点权重。
//! C ABI 句柄层仍在 `lib.rs`，本模块供 Rust 调用方与测试直接使用。

use becf_assets::{
    anim_sample as core_anim_sample, deform_normals as core_deform_normals,
    deform_positions as core_deform_positions, skin_pose as core_skin_pose, AnimClip, Rig,
    SkinWeight,
};

/// 采样指定时间的关节局部 TRS（`[tx,ty,tz,qx,qy,qz,qw,sx,sy,sz]`）。
/// `clip=None` 返回绑定局部变换。
pub fn anim_sample(rig: &Rig, clip: Option<&AnimClip>, t: f32) -> Vec<[f32; 10]> {
    core_anim_sample(rig, clip, t)
}

/// 返回每关节蒙皮矩阵 `G·IBM`（列主序 4x4）。
pub fn skin_pose(rig: &Rig, clip: Option<&AnimClip>, t: f32) -> Vec<[f32; 16]> {
    core_skin_pose(rig, clip, t)
}

/// 对位置执行 4 权重线性混合蒙皮；权重为空或长度不符时原样拷贝。
pub fn deform_positions(
    positions: &[[f32; 3]],
    skins: &[SkinWeight],
    matrices: &[[f32; 16]],
) -> Vec<[f32; 3]> {
    core_deform_positions(positions, skins, matrices)
}

/// 对法线执行蒙皮旋转并归一化。
pub fn deform_normals(
    normals: &[[f32; 3]],
    skins: &[SkinWeight],
    matrices: &[[f32; 16]],
) -> Vec<[f32; 3]> {
    core_deform_normals(normals, skins, matrices)
}

/// 一次性变形位置与法线，供编辑器/运行时渲染器在提交 GPU 前调用。
pub fn deform_mesh(
    positions: &[[f32; 3]],
    normals: &[[f32; 3]],
    skins: &[SkinWeight],
    matrices: &[[f32; 16]],
) -> (Vec<[f32; 3]>, Vec<[f32; 3]>) {
    (
        deform_positions(positions, skins, matrices),
        deform_normals(normals, skins, matrices),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use becf_assets::{AnimChannel, AnimPath, Interpolation, Joint};

    fn rig() -> Rig {
        Rig {
            joints: vec![Joint {
                name: "root".into(),
                parent: -1,
                translation: [0.0; 3],
                rotation: [0.0, 0.0, 0.0, 1.0],
                scale: [1.0; 3],
                ibm: becf_assets::identity4(),
            }],
        }
    }

    #[test]
    fn bind_pose_identity() {
        let rig = rig();
        let matrices = skin_pose(&rig, None, 0.0);
        assert_eq!(matrices.len(), 1);
        let p = [[1.0, 2.0, 3.0]];
        let skins = [SkinWeight {
            joints: [0, 0, 0, 0],
            weights: [1.0, 0.0, 0.0, 0.0],
        }];
        let out = deform_positions(&p, &skins, &matrices);
        assert!((out[0][0] - 1.0).abs() < 1e-5);
        assert!((out[0][1] - 2.0).abs() < 1e-5);
        assert!((out[0][2] - 3.0).abs() < 1e-5);
    }

    #[test]
    fn animation_sample_advances_translation() {
        let rig = rig();
        let clip = AnimClip {
            name: "move".into(),
            duration: 1.0,
            channels: vec![AnimChannel {
                joint: 0,
                path: AnimPath::Translation,
                interpolation: Interpolation::Linear,
                times: vec![0.0, 1.0],
                values: vec![0.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            }],
        };
        let local = anim_sample(&rig, Some(&clip), 0.5);
        assert!((local[0][0] - 0.5).abs() < 1e-5);
        let matrices = skin_pose(&rig, Some(&clip), 0.5);
        let p = [[0.0, 0.0, 0.0]];
        let skins = [SkinWeight {
            joints: [0, 0, 0, 0],
            weights: [1.0, 0.0, 0.0, 0.0],
        }];
        let out = deform_positions(&p, &skins, &matrices);
        assert!((out[0][0] - 0.5).abs() < 1e-5);
    }
}
