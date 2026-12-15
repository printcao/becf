//! 导入期 AnimationCurve 模型与纯函数采样。
//!
//! FBX/GLB 导入器先把关键帧归一化为秒 + 分量值，再转换为运行时
//! [`AnimChannel`]（ANM1）。该模块不依赖 Scene、文件系统或旧 majo 运行时。

use crate::rig::{AnimChannel, AnimPath, Interpolation};

/// FBX KTime 一秒对应的 tick 数（FBX SDK `KTIME_ONE_SECOND`）。
pub const FBX_KTIME_ONE_SECOND: f64 = 46_186_158_000.0;

/// 一条标量/向量分量关键帧曲线。
///
/// `values` 的分量步长由调用方按路径决定：T/S=3，R=4（四元数）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AnimationCurve {
    pub times: Vec<f32>,
    pub values: Vec<f32>,
}

impl AnimationCurve {
    pub fn new(times: Vec<f32>, values: Vec<f32>) -> Self {
        Self { times, values }
    }

    pub fn is_empty(&self) -> bool {
        self.times.is_empty() || self.values.is_empty()
    }

    /// 二分查找并线性插值单个标量分量。
    pub fn sample_scalar(&self, t: f32, component: usize, stride: usize) -> f32 {
        if self.times.is_empty() || stride == 0 {
            return 0.0;
        }
        let first = component;
        if t <= self.times[0] {
            return self.values.get(first).copied().unwrap_or(0.0);
        }
        let last_time = self.times.len() - 1;
        if t >= self.times[last_time] {
            let base = last_time * stride;
            return self.values.get(base + component).copied().unwrap_or(0.0);
        }

        let mut lo = 0usize;
        let mut hi = last_time;
        while lo + 1 < hi {
            let mid = (lo + hi) / 2;
            if self.times[mid] <= t {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        let t0 = self.times[lo];
        let t1 = self.times[hi];
        let alpha = if t1 > t0 {
            ((t - t0) / (t1 - t0)).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let a = self.values[lo * stride + component];
        let b = self.values[hi * stride + component];
        a + (b - a) * alpha
    }

    /// 转换为 ANM1 通道；调用方保证 `values.len() == times.len() * stride`。
    pub fn into_channel(
        self,
        joint: u32,
        path: AnimPath,
        interpolation: Interpolation,
    ) -> AnimChannel {
        AnimChannel {
            joint,
            path,
            interpolation,
            times: self.times,
            values: self.values,
        }
    }
}

/// FBX KTime tick → 秒。
pub fn fbx_ticks_to_seconds(ticks: i64) -> f32 {
    (ticks as f64 / FBX_KTIME_ONE_SECOND) as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scalar_curve_linear_interpolates() {
        let curve = AnimationCurve::new(vec![0.0, 1.0], vec![0.0, 10.0]);
        assert_eq!(curve.sample_scalar(0.25, 0, 1), 2.5);
        assert_eq!(curve.sample_scalar(-1.0, 0, 1), 0.0);
        assert_eq!(curve.sample_scalar(2.0, 0, 1), 10.0);
    }

    #[test]
    fn vector_curve_samples_selected_component() {
        let curve = AnimationCurve::new(
            vec![0.0, 1.0],
            vec![0.0, 1.0, 2.0, 10.0, 11.0, 12.0],
        );
        assert_eq!(curve.sample_scalar(0.5, 1, 3), 6.0);
        assert_eq!(curve.sample_scalar(0.5, 2, 3), 7.0);
    }

    #[test]
    fn fbx_time_uses_46186158000_ticks_per_second() {
        assert!((fbx_ticks_to_seconds(FBX_KTIME_ONE_SECOND as i64) - 1.0).abs() < 1e-6);
    }
}
