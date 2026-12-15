//! 骨骼蒙皮与动画姿态求值（**共享层唯一实现**，纯函数、无 I/O）。
//!
//! 阶段一硬口径（`level关卡容器-规范 §15`）：
//! - 引擎 `becf-engine::skinning` 只做薄封装（`pub use`），不允许第二份算法；
//! - `modelflowpoint.dll` 的 C ABI（`mfp_pose_eval` / `mfp_skin_apply` 等）
//!   也调用本模块，保证引擎静态调用与 DLL 动态导出结果一致；
//! - 本模块只做无状态算法与 SKN1/ANM1 解码结果的计算，**不内嵌任何项目资产**
//!   （不硬编码关节数、clip 名、资产 id）；项目骨骼/动画数据留在 `.level`
//!   的 `skin/<id>`、`anim/<id>/<clip>` 段，由上层加载后传入。
//!
//! 数据流（全部来自 SKN1/ANM1/MFP1 解码结果，不手写几何/关键帧）：
//! 1. 由绑定局部 TRS 初始化每关节；
//! 2. 按当前时间采样 clip 通道（LINEAR：平移/缩放线性、旋转球面插值；
//!    STEP 取左值），覆盖对应关节的 T/R/S；
//! 3. 沿父级链计算全局矩阵 `G_j`；
//! 4. 蒙皮矩阵 `M_j = G_j · IBM_j`（IBM 缺失/退化时回退单位阵）；
//! 5. 每顶点按 4 权重混合：`p' = Σ w_k · M_{j_k} · p`。
//!
//! 渲染器逐三角重算法线，因此这里只变形位置；法线由变形后顶点叉积得到。

use crate::{AnimClip, AnimPath, Interpolation, Joint, Rig, SkinWeight};

/// 计算某一时刻的关节全局矩阵（列主序 4x4）。
///
/// `clip=None` 时返回绑定姿态（T-pose）的全局矩阵。
pub fn pose_globals(rig: &Rig, clip: Option<&AnimClip>, t: f32) -> Vec<[f32; 16]> {
    let local = sample_local(rig, clip, t);
    globals_from_local(rig, &local)
}

/// 绑定姿态（T-pose）全局矩阵。
pub fn bind_globals(rig: &Rig) -> Vec<[f32; 16]> {
    pose_globals(rig, None, 0.0)
}

/// 采样某一时刻所有关节的局部 TRS（`[tx,ty,tz, qx,qy,qz,qw, sx,sy,sz]`）。
///
/// `clip=None` 时直接返回绑定局部变换。通道按关节下标覆盖；越界关节/空通道
/// 安全跳过。
pub fn sample_local(rig: &Rig, clip: Option<&AnimClip>, t: f32) -> Vec<[f32; 10]> {
    let n = rig.joints.len();
    let mut local: Vec<[f32; 10]> = rig
        .joints
        .iter()
        .map(|j| {
            [
                j.translation[0],
                j.translation[1],
                j.translation[2],
                j.rotation[0],
                j.rotation[1],
                j.rotation[2],
                j.rotation[3],
                j.scale[0],
                j.scale[1],
                j.scale[2],
            ]
        })
        .collect();

    if let Some(clip) = clip {
        let tt = clip.wrap_time(t, true);
        for ch in &clip.channels {
            let j = ch.joint as usize;
            if j >= n || ch.times.is_empty() || ch.values.is_empty() {
                continue;
            }
            let comps = match ch.path {
                AnimPath::Translation => 3,
                AnimPath::Rotation => 4,
                AnimPath::Scale => 3,
            };
            let (k0, k1, mut alpha) = sample_segment(&ch.times, tt);
            // STEP：取左关键帧值（alpha 强制 0，插值结果即 k0）。
            if ch.interpolation == Interpolation::Step {
                alpha = 0.0;
            }
            let base0 = k0 * comps;
            let base1 = k1 * comps;
            let dst = &mut local[j];
            match ch.path {
                AnimPath::Translation => {
                    for c in 0..3 {
                        dst[c] = lerp(ch.values[base0 + c], ch.values[base1 + c], alpha);
                    }
                }
                AnimPath::Scale => {
                    for c in 0..3 {
                        dst[7 + c] = lerp(ch.values[base0 + c], ch.values[base1 + c], alpha);
                    }
                }
                AnimPath::Rotation => {
                    let a = [
                        ch.values[base0],
                        ch.values[base0 + 1],
                        ch.values[base0 + 2],
                        ch.values[base0 + 3],
                    ];
                    let b = [
                        ch.values[base1],
                        ch.values[base1 + 1],
                        ch.values[base1 + 2],
                        ch.values[base1 + 3],
                    ];
                    let q = slerp_quat(a, b, alpha);
                    dst[3..7].copy_from_slice(&q);
                }
            }
        }
    }
    local
}

/// 由各关节局部 TRS 沿父链计算全局矩阵（父先于子，带 memo）。
///
/// 兼容节点数组乱序；环/越界父下标保护，避免无限递归与越界 panic。
pub fn globals_from_local(rig: &Rig, local: &[[f32; 10]]) -> Vec<[f32; 16]> {
    let n = rig.joints.len();
    let mut global = vec![identity4(); n];
    let mut done = vec![false; n];
    let mut visiting = vec![false; n];
    for i in 0..n {
        compute_global(i, rig, local, &mut global, &mut done, &mut visiting);
    }
    global
}

/// 两 clip 交叉混合后的全局矩阵（Animator crossfade 的纯函数内核）。
///
/// 分别采样 A/B 的局部 TRS（`None` 表示该侧用绑定姿态），按权重
/// `w_a/(w_a+w_b)` 对平移/缩放做线性混合、旋转做球面插值，再算全局矩阵。
/// 权重和 ≤ 0 时返回绑定姿态。
pub fn pose_globals_two(
    rig: &Rig,
    a: Option<(&AnimClip, f32)>,
    w_a: f32,
    b: Option<(&AnimClip, f32)>,
    w_b: f32,
) -> Vec<[f32; 16]> {
    let la = sample_local(rig, a.map(|(c, _)| c), a.map(|(_, t)| t).unwrap_or(0.0));
    let lb = sample_local(rig, b.map(|(c, _)| c), b.map(|(_, t)| t).unwrap_or(0.0));
    let sum = w_a + w_b;
    if sum <= 1e-8 {
        return globals_from_local(rig, &la);
    }
    // slerp/lerp 的插值参数是 B 侧权重（从 A 向 B 混合）。
    let wb = w_b / sum;
    let mut mixed = vec![[0.0f32; 10]; rig.joints.len()];
    for i in 0..rig.joints.len() {
        let x = &la[i];
        let y = &lb[i];
        let q = slerp_quat([x[3], x[4], x[5], x[6]], [y[3], y[4], y[5], y[6]], wb);
        mixed[i] = [
            lerp(x[0], y[0], wb),
            lerp(x[1], y[1], wb),
            lerp(x[2], y[2], wb),
            q[0],
            q[1],
            q[2],
            q[3],
            lerp(x[7], y[7], wb),
            lerp(x[8], y[8], wb),
            lerp(x[9], y[9], wb),
        ];
    }
    globals_from_local(rig, &mixed)
}

fn compute_global(
    i: usize,
    rig: &Rig,
    local: &[[f32; 10]],
    global: &mut [[f32; 16]],
    done: &mut [bool],
    visiting: &mut [bool],
) {
    if done[i] {
        return;
    }
    // 畸形父子环：断开并按单位矩阵处理，避免无限递归栈溢出。
    if visiting[i] {
        global[i] = identity4();
        done[i] = true;
        return;
    }
    visiting[i] = true;
    let parent = rig.joints[i].parent;
    let lm = compose_trs(local[i]);
    if parent < 0 {
        global[i] = lm;
    } else {
        let p = parent as usize;
        if p >= rig.joints.len() {
            global[i] = lm; // 父下标越界：按根处理
        } else {
            compute_global(p, rig, local, global, done, visiting);
            global[i] = mul4(&global[p], &lm);
        }
    }
    visiting[i] = false;
    done[i] = true;
}

/// 关节的有效逆绑定矩阵：IBM 缺失（全 0 / 非有限值）时回退单位阵。
///
/// GLB 规范中缺失 `inverseBindMatrices` 时 IBM 即单位阵；SKN1 解码侧也会把
/// 缺省 IBM 填成单位阵。这里再做一道运行时防御，避免脏数据（全 0 IBM）把
/// 顶点塌到原点。
pub fn effective_ibm(joint: &Joint) -> [f32; 16] {
    let m = joint.ibm;
    let missing = m.iter().any(|x| !x.is_finite()) || m.iter().all(|x| *x == 0.0);
    if missing {
        identity4()
    } else {
        m
    }
}

/// 蒙皮矩阵 `G_j · IBM_j`。
pub fn skin_matrices(rig: &Rig, globals: &[[f32; 16]]) -> Vec<[f32; 16]> {
    rig.joints
        .iter()
        .enumerate()
        .map(|(i, j)| mul4(&globals[i], &effective_ibm(j)))
        .collect()
}

/// 便捷组合：给定 clip 与时间，直接返回每关节蒙皮矩阵（`G·IBM`）。
pub fn pose_skin_matrices(rig: &Rig, clip: Option<&AnimClip>, t: f32) -> Vec<[f32; 16]> {
    let globals = pose_globals(rig, clip, t);
    skin_matrices(rig, &globals)
}

/// 稳定命名的蒙皮姿态入口：返回每关节 `G·IBM`（列主序 4x4）。
///
/// `clip=None` 表示 bind pose；该函数不依赖 Scene/运行时句柄，可直接被
/// `modelflowpoint`、`becf-engine::skin_runtime` 与编辑器渲染集成调用。
pub fn skin_pose(rig: &Rig, clip: Option<&AnimClip>, t: f32) -> Vec<[f32; 16]> {
    pose_skin_matrices(rig, clip, t)
}

/// 稳定命名的动画采样入口：返回每关节局部 TRS（`[tx,ty,tz,qx,qy,qz,qw,sx,sy,sz]`）。
pub fn anim_sample(rig: &Rig, clip: Option<&AnimClip>, t: f32) -> Vec<[f32; 10]> {
    sample_local(rig, clip, t)
}

/// 对单个网格的顶点做 4 权重线性混合蒙皮，输出新的位置数组。
///
/// `skins` 与 `positions` 等长；空 skins 或长度不符时原样拷贝（无皮肤网格）。
pub fn deform_positions(
    positions: &[[f32; 3]],
    skins: &[SkinWeight],
    skin_mats: &[[f32; 16]],
) -> Vec<[f32; 3]> {
    if skins.is_empty() || skins.len() != positions.len() {
        return positions.to_vec();
    }
    let mut out = Vec::with_capacity(positions.len());
    for (p, sw) in positions.iter().zip(skins.iter()) {
        let mut acc = [0.0f32; 3];
        let mut wsum = 0.0f32;
        for k in 0..4 {
            let w = sw.weights[k];
            if w <= 0.0 {
                continue;
            }
            let j = sw.joints[k] as usize;
            if j >= skin_mats.len() {
                continue;
            }
            let v = transform_point(&skin_mats[j], *p);
            acc[0] += w * v[0];
            acc[1] += w * v[1];
            acc[2] += w * v[2];
            wsum += w;
        }
        if wsum > 1e-8 {
            let inv = 1.0 / wsum;
            acc[0] *= inv;
            acc[1] *= inv;
            acc[2] *= inv;
        } else {
            // 权重全 0：保持原顶点，避免塌到原点。
            acc = *p;
        }
        out.push(acc);
    }
    out
}

/// 顶点法线的蒙皮变形：用蒙皮矩阵的 3×3 线性部分（列主序前 3 列）旋转法线，
/// 归一化后输出。法线不做平移，逐顶点 4 权重混合后归一化（与位置同源骨骼，
/// 保证光照随姿态一起动，而不是绑定姿态的死法线）。
pub fn deform_normals(
    normals: &[[f32; 3]],
    skins: &[SkinWeight],
    skin_mats: &[[f32; 16]],
) -> Vec<[f32; 3]> {
    if skins.is_empty() || skins.len() != normals.len() {
        return normals.to_vec();
    }
    let mut out = Vec::with_capacity(normals.len());
    for (n, sw) in normals.iter().zip(skins.iter()) {
        let mut acc = [0.0f32; 3];
        let mut wsum = 0.0f32;
        for k in 0..4 {
            let w = sw.weights[k];
            if w <= 0.0 {
                continue;
            }
            let j = sw.joints[k] as usize;
            if j >= skin_mats.len() {
                continue;
            }
            let m = &skin_mats[j];
            // 列主序：m[0..3] 第 1 列、m[4..7] 第 2 列、m[8..11] 第 3 列。
            let r0 = m[0] * n[0] + m[4] * n[1] + m[8] * n[2];
            let r1 = m[1] * n[0] + m[5] * n[1] + m[9] * n[2];
            let r2 = m[2] * n[0] + m[6] * n[1] + m[10] * n[2];
            acc[0] += w * r0;
            acc[1] += w * r1;
            acc[2] += w * r2;
            wsum += w;
        }
        if wsum > 1e-8 {
            let inv = 1.0 / wsum;
            acc[0] *= inv;
            acc[1] *= inv;
            acc[2] *= inv;
            let len = (acc[0] * acc[0] + acc[1] * acc[1] + acc[2] * acc[2]).sqrt();
            if len > 1e-8 {
                acc[0] /= len;
                acc[1] /= len;
                acc[2] /= len;
            } else {
                acc = *n;
            }
        } else {
            acc = *n;
        }
        out.push(acc);
    }
    out
}

/// 采样二分：返回 (左关键帧, 右关键帧, 插值 alpha)。STEP 时 alpha=0。
fn sample_segment(times: &[f32], t: f32) -> (usize, usize, f32) {
    let n = times.len();
    if n == 1 || t <= times[0] {
        return (0, 0, 0.0);
    }
    if t >= times[n - 1] {
        return (n - 1, n - 1, 0.0);
    }
    // 找第一个 times[i] > t。
    let mut lo = 0usize;
    let mut hi = n - 1;
    while lo + 1 < hi {
        let mid = (lo + hi) / 2;
        if times[mid] <= t {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    let t0 = times[lo];
    let t1 = times[hi];
    let alpha = if t1 > t0 {
        ((t - t0) / (t1 - t0)).clamp(0.0, 1.0)
    } else {
        0.0
    };
    (lo, hi, alpha)
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

/// 四元数球面线性插值（最短弧）。
fn slerp_quat(a: [f32; 4], b: [f32; 4], t: f32) -> [f32; 4] {
    // 端点直接返回，避免 t=0/1 时在 k0==k1（dot=1）走近似分支产生数值放大。
    if t <= 0.0 {
        return a;
    }
    if t >= 1.0 {
        return b;
    }
    let mut dot = a[0] * b[0] + a[1] * b[1] + a[2] * b[2] + a[3] * b[3];
    let mut bb = b;
    if dot < 0.0 {
        dot = -dot;
        bb = [-b[0], -b[1], -b[2], -b[3]];
    }
    if dot > 0.9995 {
        // 近似线性并按**四个分量**归一化（漏 w 会把近单位四元数放大）。
        let mut r = [
            lerp(a[0], bb[0], t),
            lerp(a[1], bb[1], t),
            lerp(a[2], bb[2], t),
            lerp(a[3], bb[3], t),
        ];
        let len = (r[0] * r[0] + r[1] * r[1] + r[2] * r[2] + r[3] * r[3]).sqrt();
        if len > 1e-8 {
            let inv = 1.0 / len;
            for x in &mut r {
                *x *= inv;
            }
        }
        return r;
    }
    let theta = dot.acos();
    let sin_theta = theta.sin();
    let w0 = ((1.0 - t) * theta).sin() / sin_theta;
    let w1 = (t * theta).sin() / sin_theta;
    [
        a[0] * w0 + bb[0] * w1,
        a[1] * w0 + bb[1] * w1,
        a[2] * w0 + bb[2] * w1,
        a[3] * w0 + bb[3] * w1,
    ]
}

// ---------------- 列主序 4x4 小矩阵 ----------------

pub fn identity4() -> [f32; 16] {
    [
        1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
    ]
}

/// 列主序 C = A · B。
pub fn mul4(a: &[f32; 16], b: &[f32; 16]) -> [f32; 16] {
    let mut c = [0.0f32; 16];
    for col in 0..4 {
        for row in 0..4 {
            let mut s = 0.0;
            for k in 0..4 {
                s += a[k * 4 + row] * b[col * 4 + k];
            }
            c[col * 4 + row] = s;
        }
    }
    c
}

/// 列主序 4x4 求逆；奇异/非有限矩阵回退单位阵，避免污染后续蒙皮。
pub fn inverse4(m: &[f32; 16]) -> [f32; 16] {
    let mut a = [[0.0f64; 8]; 4];
    for row in 0..4 {
        for col in 0..4 {
            a[row][col] = m[col * 4 + row] as f64;
            a[row][4 + col] = if row == col { 1.0 } else { 0.0 };
        }
    }
    for col in 0..4 {
        let pivot = (col..4)
            .max_by(|&r, &s| {
                a[r][col]
                    .abs()
                    .partial_cmp(&a[s][col].abs())
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .unwrap_or(col);
        if a[pivot][col].abs() < 1e-12 {
            return identity4();
        }
        a.swap(col, pivot);
        let diag = a[col][col];
        for j in col..8 {
            a[col][j] /= diag;
        }
        for row in 0..4 {
            if row == col {
                continue;
            }
            let factor = a[row][col];
            for j in col..8 {
                a[row][j] -= factor * a[col][j];
            }
        }
    }
    let mut out = [0.0f32; 16];
    for row in 0..4 {
        for col in 0..4 {
            out[col * 4 + row] = a[row][4 + col] as f32;
        }
    }
    out
}

pub fn transform_point(m: &[f32; 16], p: [f32; 3]) -> [f32; 3] {
    let x = p[0];
    let y = p[1];
    let z = p[2];
    [
        m[0] * x + m[4] * y + m[8] * z + m[12],
        m[1] * x + m[5] * y + m[9] * z + m[13],
        m[2] * x + m[6] * y + m[10] * z + m[14],
    ]
}

/// 由 T/R/S 组合列主序矩阵 T·R·S。
pub fn compose_trs(l: [f32; 10]) -> [f32; 16] {
    let t = [l[0], l[1], l[2]];
    let q = [l[3], l[4], l[5], l[6]];
    let s = [l[7], l[8], l[9]];
    let [qx, qy, qz, qw] = q;
    // 标准四元数旋转（行主序 3x3）：
    // [1-2(y²+z²)  2(xy-wz)      2(xz+wy)
    //  2(xy+wz)      1-2(x²+z²)  2(yz-wx)
    //  2(xz-wy)      2(yz+wx)     1-2(x²+y²)]
    let rr = [
        [
            1.0 - 2.0 * (qy * qy + qz * qz),
            2.0 * (qx * qy - qw * qz),
            2.0 * (qx * qz + qw * qy),
        ],
        [
            2.0 * (qx * qy + qw * qz),
            1.0 - 2.0 * (qx * qx + qz * qz),
            2.0 * (qy * qz - qw * qx),
        ],
        [
            2.0 * (qx * qz - qw * qy),
            2.0 * (qy * qz + qw * qx),
            1.0 - 2.0 * (qx * qx + qy * qy),
        ],
    ];
    // 列主序存储：m[col*4+row] = rr[row][col]，并乘缩放、加平移。
    let mut m = [0.0f32; 16];
    for col in 0..3 {
        for row in 0..3 {
            m[col * 4 + row] = rr[row][col] * s[col];
        }
    }
    m[12] = t[0];
    m[13] = t[1];
    m[14] = t[2];
    m[15] = 1.0;
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one_bone_rig() -> Rig {
        Rig {
            joints: vec![Joint {
                name: "J".into(),
                parent: -1,
                translation: [0.0, 0.0, 0.0],
                rotation: [0.0, 0.0, 0.0, 1.0],
                scale: [1.0; 3],
                ibm: identity4(),
            }],
        }
    }

    fn rot_clip(name: &str, duration: f32, q_end: [f32; 4], interp: Interpolation) -> AnimClip {
        AnimClip {
            name: name.into(),
            duration,
            channels: vec![crate::AnimChannel {
                joint: 0,
                path: AnimPath::Rotation,
                interpolation: interp,
                times: vec![0.0, duration],
                values: vec![
                    0.0, 0.0, 0.0, 1.0, q_end[0], q_end[1], q_end[2], q_end[3],
                ],
            }],
        }
    }

    fn one_weight(joint: u16) -> SkinWeight {
        SkinWeight {
            joints: [joint, 0, 0, 0],
            weights: [1.0, 0.0, 0.0, 0.0],
        }
    }

    #[test]
    fn bind_pose_deform_is_identity() {
        let rig = one_bone_rig();
        let mats = pose_skin_matrices(&rig, None, 0.0);
        let pos = [[1.0, 2.0, 3.0]];
        let out = deform_positions(&pos, &[one_weight(0)], &mats);
        assert!((out[0][0] - 1.0).abs() < 1e-5);
        assert!((out[0][1] - 2.0).abs() < 1e-5);
        assert!((out[0][2] - 3.0).abs() < 1e-5);
    }

    #[test]
    fn rotation_clip_moves_vertex() {
        // 绕 Y 旋转 90°：(1,0,0) -> (0,0,-1)（列主序约定）。
        let rig = one_bone_rig();
        let clip = rot_clip("turn", 1.0, [0.0, 0.70710678, 0.0, 0.70710678], Interpolation::Linear);
        let mats = pose_skin_matrices(&rig, Some(&clip), 0.999);
        let pos = [[1.0, 0.0, 0.0]];
        let out = deform_positions(&pos, &[one_weight(0)], &mats);
        assert!((out[0][0]).abs() < 2e-3, "x={}", out[0][0]);
        assert!((out[0][2] + 1.0).abs() < 2e-3, "z={}", out[0][2]);
    }

    #[test]
    fn empty_skins_copies_positions() {
        let rig = one_bone_rig();
        let mats = pose_skin_matrices(&rig, None, 0.0);
        let pos = [[0.5, 0.5, 0.5]];
        let out = deform_positions(&pos, &[], &mats);
        assert_eq!(out, pos);
    }

    #[test]
    fn step_interpolation_holds_left_value() {
        // STEP：t=0.9 仍取第 0 帧（单位四元数），顶点不应移动。
        let rig = one_bone_rig();
        let clip = rot_clip("step", 1.0, [0.0, 0.70710678, 0.0, 0.70710678], Interpolation::Step);
        let mats = pose_skin_matrices(&rig, Some(&clip), 0.9);
        let pos = [[1.0, 0.0, 0.0]];
        let out = deform_positions(&pos, &[one_weight(0)], &mats);
        assert!((out[0][0] - 1.0).abs() < 1e-5, "STEP 左值应保持 x=1，实际 {}", out[0][0]);
        assert!(out[0][2].abs() < 1e-5);
    }

    #[test]
    fn two_clips_switch_and_return_to_bind() {
        let rig = one_bone_rig();
        let turn_y = rot_clip("turn_y", 1.0, [0.0, 0.70710678, 0.0, 0.70710678], Interpolation::Linear);
        let turn_x = rot_clip("turn_x", 1.0, [0.70710678, 0.0, 0.0, 0.70710678], Interpolation::Linear);
        let pos = [[0.0, 1.0, 0.0]];

        let oy = deform_positions(&pos, &[one_weight(0)], &pose_skin_matrices(&rig, Some(&turn_y), 0.999));
        let ox = deform_positions(&pos, &[one_weight(0)], &pose_skin_matrices(&rig, Some(&turn_x), 0.999));

        assert!(
            (oy[0][2] - ox[0][2]).abs() > 0.5 || (oy[0][1] - ox[0][1]).abs() > 0.5,
            "两 clip 姿态应不同：y={oy:?} x={ox:?}"
        );

        let ob = deform_positions(&pos, &[one_weight(0)], &pose_skin_matrices(&rig, None, 0.0));
        assert!((ob[0][1] - 1.0).abs() < 1e-5);
    }

    #[test]
    fn four_weights_blend_across_four_bones() {
        // 4 个根关节，各自平移到不同位置；顶点在原点，4 权重各 0.25。
        let mut rig = Rig::default();
        for (i, t) in [
            [1.0, 0.0, 0.0],
            [0.0, 1.0, 0.0],
            [0.0, 0.0, 1.0],
            [0.0, 0.0, 0.0],
        ]
        .iter()
        .enumerate()
        {
            rig.joints.push(Joint {
                name: format!("B{i}"),
                parent: -1,
                translation: *t,
                rotation: [0.0, 0.0, 0.0, 1.0],
                scale: [1.0; 3],
                ibm: identity4(),
            });
        }
        let mats = pose_skin_matrices(&rig, None, 0.0);
        let pos = [[0.0, 0.0, 0.0]];
        let skins = vec![SkinWeight {
            joints: [0, 1, 2, 3],
            weights: [0.25, 0.25, 0.25, 0.25],
        }];
        let out = deform_positions(&pos, &skins, &mats);
        assert!((out[0][0] - 0.25).abs() < 1e-5, "x={}", out[0][0]);
        assert!((out[0][1] - 0.25).abs() < 1e-5, "y={}", out[0][1]);
        assert!((out[0][2] - 0.25).abs() < 1e-5, "z={}", out[0][2]);
    }

    #[test]
    fn missing_ibm_falls_back_to_identity() {
        let mut rig = one_bone_rig();
        rig.joints[0].ibm = [0.0; 16];
        let mats = pose_skin_matrices(&rig, None, 0.0);
        assert_eq!(mats[0], identity4());
        let pos = [[1.0, 2.0, 3.0]];
        let out = deform_positions(&pos, &[one_weight(0)], &mats);
        assert!((out[0][0] - 1.0).abs() < 1e-5);
        assert!((out[0][1] - 2.0).abs() < 1e-5);
        assert!((out[0][2] - 3.0).abs() < 1e-5);
    }

    #[test]
    fn near_identity_first_frame_at_t0_not_exploded() {
        // 回归：slerp 近似分支曾只按 xyz 归一化，t=0（k0==k1）时把近单位
        // 四元数的 w 放大到 1e7，导致真实角色蒙皮顶点飞散。
        let rig = one_bone_rig();
        let clip = AnimClip {
            name: "tiny".into(),
            duration: 1.0,
            channels: vec![crate::AnimChannel {
                joint: 0,
                path: AnimPath::Rotation,
                interpolation: Interpolation::Linear,
                times: vec![0.0, 1.0],
                values: vec![1e-7, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0],
            }],
        };
        let local = sample_local(&rig, Some(&clip), 0.0);
        // TRS 布局：[tx,ty,tz, qx,qy,qz,qw, sx,sy,sz]。
        let qx = local[0][3];
        let qw = local[0][6];
        assert!(qw.is_finite() && qw.abs() < 2.0, "qw={qw}");
        assert!((qw - 1.0).abs() < 1e-5, "qw={qw}");
        assert!(qx.abs() < 1e-5, "qx={qx}");
        let mats = skin_matrices(&rig, &pose_globals(&rig, Some(&clip), 0.0));
        let pos = [[1.0, 0.0, 0.0]];
        let out = deform_positions(&pos, &[one_weight(0)], &mats);
        assert!((out[0][0] - 1.0).abs() < 1e-4);
    }

    #[test]
    fn two_clip_blend_half_weights_is_average() {
        let rig = one_bone_rig();
        let a = rot_clip("a", 1.0, [0.0, 0.70710678, 0.0, 0.70710678], Interpolation::Linear);
        let g = pose_globals_two(&rig, Some((&a, 0.999)), 0.5, None, 0.5);
        let mats = skin_matrices(&rig, &g);
        let pos = [[1.0, 0.0, 0.0]];
        let out = deform_positions(&pos, &[one_weight(0)], &mats);
        // 90° 与绑定姿态各半权重 slerp → 45°：x≈0.7071，z≈-0.7071（Y 旋转符号约定）。
        assert!(out[0][0] > 0.66 && out[0][0] < 0.76, "x={}", out[0][0]);
        assert!(out[0][2] < -0.66 && out[0][2] > -0.76, "z={}", out[0][2]);
    }
}
