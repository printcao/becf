//! 引擎侧骨骼蒙皮/动画姿态入口（**薄封装**）。
//!
//! 阶段一硬口径（`level关卡容器-规范 §15`）：蒙皮/动画算法的唯一实现位于
//! 共享层 [`becf_assets::skin`]，引擎与 `modelflowpoint.dll` 的 C ABI 都调用
//! 它，禁止在引擎或 DLL 里复制第二份矩阵/插值实现。
//!
//! 本模块仅做 `pub use` 转发，保留 `becf_engine::skinning::*` 这一稳定调用面，
//! 供场景运行时（scene_runtime，下一阶段接线）、editor_render 与无头探针使用。
//!
//! 数据来源仍是 `becf_assets::rig`（SKN1/ANM1）与 `becf_assets::model`
//! （MFP1 顶点皮肤权重）；本模块不依赖 becf-majo，也不内嵌任何项目资产名/
//! 关节数/clip 名。

pub use becf_assets::skin::*;
