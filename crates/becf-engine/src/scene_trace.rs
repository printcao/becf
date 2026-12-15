//! 场景几何诊断（M-C 取证）：**per-mesh 三角形级计数**，不做逐像素。
//!
//! 目的：枪战"地面/场景画得对不对"的争议必须落到可复现的数字上——
//! 每个网格提交了多少三角形、有多少因为**背面**、**近平面后**、**完全出屏**、
//! **退化**而实际不可见，以及它的世界 AABB 与屏幕包围盒。
//!
//! 红线：这里只做**顶点/三角形级**几何统计（每顶点一次矩阵乘），
//! 不读回像素、不做 CPU 光栅；真正的实现仍旧全部走 GPU。
//!
//! 开关：`BECF_SCENE_TRACE=<路径>`（`1` = `logs/scene_trace.jsonl`）。
//! 每帧追加一行 JSON，便于 `jq`/PowerShell 过滤某个实体的历史曲线。

use becf_core::math::{Mat4, Vec3};

/// 单个网格（一个实体的一批 part）的逐帧几何统计。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MeshStats {
    /// 提交的三角形总数（= `indices.len()/3`，与 `LoadedMesh::draw` 一致）。
    pub tris: u32,
    /// 退化三角形（任一顶点索引越界，或世界坐标出现 NaN/Inf）。
    pub degenerate: u32,
    /// 背面三角形（屏幕空间绕序判定；与 GPU 剔除口径一致）。
    pub backface: u32,
    /// 三个顶点**全部**在近平面之后的三角形。
    pub behind_near: u32,
    /// 有顶点落在 `w≈0`（正好穿过近平面的三角形），只能交给 GPU 裁剪。
    pub near_w_zero: u32,
    /// 投影后完全落在 NDC [-1,1]² 之外的三角形。
    pub offscreen: u32,
    /// 至少部分落在屏幕内的三角形（真正可能的可见三角）。
    pub on_screen: u32,
    /// 顶点世界坐标包围盒。
    pub world_min: [f32; 3],
    pub world_max: [f32; 3],
    /// 顶点 NDC 包围盒（未裁剪，可能超出 ±1）。
    pub ndc_min: [f32; 2],
    pub ndc_max: [f32; 2],
}

impl MeshStats {
    pub fn new() -> Self {
        Self {
            world_min: [f32::INFINITY; 3],
            world_max: [f32::NEG_INFINITY; 3],
            ndc_min: [f32::INFINITY; 2],
            ndc_max: [f32::NEG_INFINITY; 2],
            ..Default::default()
        }
    }

    /// 屏幕覆盖率：NDC 包围盒与 [-1,1]² 的交集面积 / 4。0 = 完全不可见，1 = 铺满。
    pub fn screen_ratio(&self) -> f32 {
        if !self.ndc_min[0].is_finite() || !self.ndc_max[0].is_finite() {
            return 0.0;
        }
        let ix = (self.ndc_max[0].min(1.0) - self.ndc_min[0].max(-1.0)).max(0.0);
        let iy = (self.ndc_max[1].min(1.0) - self.ndc_min[1].max(-1.0)).max(0.0);
        ix * iy / 4.0
    }

    /// 一行 JSON（不含换行），字段稳定便于脚本消费。
    pub fn to_json(&self) -> String {
        format!(
            "{{\"tris\":{},\"degenerate\":{},\"backface\":{},\"behind_near\":{},\"near_w_zero\":{},\"offscreen\":{},\"on_screen\":{},\"screen_ratio\":{:.4},\"world_min\":[{:.3},{:.3},{:.3}],\"world_max\":[{:.3},{:.3},{:.3}]}}",
            self.tris,
            self.degenerate,
            self.backface,
            self.behind_near,
            self.near_w_zero,
            self.offscreen,
            self.on_screen,
            self.screen_ratio(),
            finite_or_zero(self.world_min[0]),
            finite_or_zero(self.world_min[1]),
            finite_or_zero(self.world_min[2]),
            finite_or_zero(self.world_max[0]),
            finite_or_zero(self.world_max[1]),
            finite_or_zero(self.world_max[2]),
        )
    }
}

fn finite_or_zero(v: f32) -> f32 {
    if v.is_finite() {
        v
    } else {
        0.0
    }
}

/// 把 `BECF_SCENE_TRACE` 的值解成落盘路径：`1` 用 `logs/scene_trace.jsonl`。
pub fn resolve_path(v: &str) -> std::path::PathBuf {
    let v = v.trim();
    if v.is_empty() || v == "1" {
        std::path::PathBuf::from("logs/scene_trace.jsonl")
    } else {
        std::path::PathBuf::from(v)
    }
}

/// 追加一帧：`{"frame":N,"view":{"eye":[..],"target":[..],"vp":[w,h]},"meshes":[{"entity":..,"key":..,<stats>}]}`。
///
/// 追加式 JSONL：一次长跑落下几千帧也不会覆盖历史，方便对比"移动前/后"。
pub fn write_frame(
    path: &std::path::Path,
    frame: u64,
    eye: [f32; 3],
    target: [f32; 3],
    vp: (f32, f32),
    rows: &[(String, String, MeshStats)],
) -> std::io::Result<()> {
    use std::io::Write;
    let mut line = String::with_capacity(256 + rows.len() * 192);
    line.push_str(&format!(
        "{{\"frame\":{},\"view\":{{\"eye\":[{:.3},{:.3},{:.3}],\"target\":[{:.3},{:.3},{:.3}],\"vp\":[{:.0},{:.0}]}},\"meshes\":[",
        frame, eye[0], eye[1], eye[2], target[0], target[1], target[2], vp.0, vp.1
    ));
    for (i, (name, key, st)) in rows.iter().enumerate() {
        if i > 0 {
            line.push(',');
        }
        line.push_str(&format!(
            "{{\"entity\":{},\"key\":{},\"stats\":{}}}",
            json_str(name),
            json_str(key),
            st.to_json()
        ));
    }
    line.push_str("]}\n");
    if let Some(dir) = path.parent() {
        if !dir.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(dir);
        }
    }
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    f.write_all(line.as_bytes())
}

/// 最小 JSON 字符串转义（实体名可能带引号/反斜杠）。
fn json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// 世界点：与 `editor_render::world_point` 同一口径（绕 Y 旋转 + 缩放 + 平移）。
fn to_world(pos: [f32; 3], yaw: f32, scale: [f32; 3], p: [f32; 3]) -> Vec3 {
    let (s, c) = yaw.sin_cos();
    let x = p[0] * scale[0];
    let y = p[1] * scale[1];
    let z = p[2] * scale[2];
    Vec3::new(pos[0] + x * c + z * s, pos[1] + y, pos[2] - x * s + z * c)
}

/// 齐次裁剪空间（列主序矩阵，见 `becf_core::math::Mat4` 约定）。
fn clip(mvp: &Mat4, p: Vec3) -> [f32; 4] {
    let m = &mvp.m;
    [
        m[0][0] * p.x + m[1][0] * p.y + m[2][0] * p.z + m[3][0],
        m[0][1] * p.x + m[1][1] * p.y + m[2][1] * p.z + m[3][1],
        m[0][2] * p.x + m[1][2] * p.y + m[2][2] * p.z + m[3][2],
        m[0][3] * p.x + m[1][3] * p.y + m[2][3] * p.z + m[3][3],
    ]
}

fn ndc(c: [f32; 4]) -> [f32; 2] {
    let w = if c[3].abs() < 1e-6 { 1e-6 } else { c[3] };
    [c[0] / w, c[1] / w]
}

/// 屏幕空间有向面积（>0 = 逆时针，即面向观察者）。
fn signed_area(a: [f32; 2], b: [f32; 2], c: [f32; 2]) -> f32 {
    (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])
}

/// 累加一个网格（可多次调用累积多个 part）。
pub fn accumulate(
    stats: &mut MeshStats,
    mvp: &Mat4,
    pos: [f32; 3],
    yaw: f32,
    scale: [f32; 3],
    positions: &[[f32; 3]],
    indices: &[u32],
) {
    // 顶点级：世界包围盒 + NDC 包围盒，只算一次。
    let mut world = Vec::with_capacity(positions.len());
    let mut ndcs: Vec<Option<[f32; 2]>> = Vec::with_capacity(positions.len());
    let mut clip_w = Vec::with_capacity(positions.len());
    for p in positions {
        let w = to_world(pos, yaw, scale, *p);
        world.push(w);
        if w.x.is_finite() && w.y.is_finite() && w.z.is_finite() {
            for k in 0..3 {
                let v = [w.x, w.y, w.z][k];
                if v < stats.world_min[k] {
                    stats.world_min[k] = v;
                }
                if v > stats.world_max[k] {
                    stats.world_max[k] = v;
                }
            }
        }
        let c = clip(mvp, w);
        clip_w.push(c[3]);
        // NDC 包围盒只统计**相机前方**的顶点：w<=0 的点投影会翻到反侧，
        // 混进来会让"相机背后"的网格显示出一个假的屏幕覆盖率。
        if c[3] <= 1e-6 || !c[3].is_finite() {
            ndcs.push(None);
            continue;
        }
        let n = ndc(c);
        if n[0].is_finite() && n[1].is_finite() {
            for k in 0..2 {
                if n[k] < stats.ndc_min[k] {
                    stats.ndc_min[k] = n[k];
                }
                if n[k] > stats.ndc_max[k] {
                    stats.ndc_max[k] = n[k];
                }
            }
            ndcs.push(Some(n));
        } else {
            ndcs.push(None);
        }
    }

    let mut i = 0;
    while i + 2 < indices.len() {
        let (ia, ib, ic) = (
            indices[i] as usize,
            indices[i + 1] as usize,
            indices[i + 2] as usize,
        );
        i += 3;
        stats.tris += 1;
        if ia >= positions.len() || ib >= positions.len() || ic >= positions.len() {
            stats.degenerate += 1;
            continue;
        }
        // 先判"整体在相机背后"，再看投影：背后顶点没有可信的 NDC。
        if clip_w[ia] <= 0.0 && clip_w[ib] <= 0.0 && clip_w[ic] <= 0.0 {
            stats.behind_near += 1;
            continue;
        }
        let (Some(na), Some(nb), Some(nc)) = (ndcs[ia], ndcs[ib], ndcs[ic]) else {
            // 有顶点 w≈0：判为"跨近平面的坏三角形"，交给 GPU 裁剪，这里单独计数。
            stats.near_w_zero += 1;
            continue;
        };
        let (na, nb, nc) = (na, nb, nc);
        let area = signed_area(na, nb, nc);
        if area <= 0.0 {
            stats.backface += 1;
            // 背面三角形在屏幕空间同样投影，参与"是否出屏"的判断，但不算可见。
        }
        let on = na[0].max(nb[0]).max(nc[0]).max(-1.0) <= 1.0
            && na[0].min(nb[0]).min(nc[0]).min(1.0) >= -1.0
            && na[1].max(nb[1]).max(nc[1]).max(-1.0) <= 1.0
            && na[1].min(nb[1]).min(nc[1]).min(1.0) >= -1.0;
        if on {
            if area > 0.0 {
                stats.on_screen += 1;
            }
        } else {
            stats.offscreen += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 引擎约定：相机朝 **-Z**（与 `Mat4::look_at` / `perspective` 一致），
    /// 屏幕 x 右、y 上，CCW 为正面（与 `gl_fixed` 的 `glFrontFace(CCW)` 口径一致）。
    fn mvp_standard() -> Mat4 {
        let proj = Mat4::perspective(60f32.to_radians(), 16.0 / 9.0, 0.1, 100.0);
        let view = Mat4::look_at(
            Vec3::new(0.0, 0.0, 5.0),
            Vec3::new(0.0, 0.0, 0.0),
            Vec3::new(0.0, 1.0, 0.0),
        );
        proj.mul(&view)
    }

    /// 正对相机、逆时针（面向观察者）绕序的四边形，位于世界原点、相机在 +Z 5 米处。
    fn facing_quad() -> ([[f32; 3]; 4], [u32; 6]) {
        let pos = [
            [-1.0, -1.0, 0.0],
            [1.0, -1.0, 0.0],
            [1.0, 1.0, 0.0],
            [-1.0, 1.0, 0.0],
        ];
        (pos, [0, 1, 2, 0, 2, 3])
    }

    #[test]
    fn facing_quad_is_on_screen_and_not_backfaced() {
        let mvp = mvp_standard();
        let (pos, idx) = facing_quad();
        let mut st = MeshStats::new();
        accumulate(&mut st, &mvp, [0.0, 0.0, 0.0], 0.0, [1.0, 1.0, 1.0], &pos, &idx);
        assert_eq!(st.tris, 2);
        assert_eq!(st.degenerate, 0);
        assert_eq!(st.backface, 0, "正对相机的绕序不该被判成背面");
        assert_eq!(st.behind_near, 0);
        assert!(st.on_screen >= 1, "至少一个三角形落在屏幕内: {st:?}");
        assert!(st.screen_ratio() > 0.01, "NDC 包围盒应有面积: {}", st.screen_ratio());
    }

    #[test]
    fn flipped_winding_counts_as_backface() {
        let mvp = mvp_standard();
        let (pos, _) = facing_quad();
        // 反向绕序（0,2,1 / 0,3,2）→ 屏幕空间有向面积为负。
        let idx = [0, 2, 1, 0, 3, 2];
        let mut st = MeshStats::new();
        accumulate(&mut st, &mvp, [0.0, 0.0, 0.0], 0.0, [1.0, 1.0, 1.0], &pos, &idx);
        assert_eq!(st.backface, 2, "反向绕序必须被判成背面: {st:?}");
        assert_eq!(st.on_screen, 0, "背面三角不计入可见: {st:?}");
    }

    #[test]
    fn quad_behind_camera_is_behind_near() {
        let mvp = mvp_standard();
        let (mut pos, idx) = facing_quad();
        for p in &mut pos {
            p[2] = 50.0; // 相机背后（镜头在 +Z 5 米处）
        }
        let mut st = MeshStats::new();
        accumulate(&mut st, &mvp, [0.0, 0.0, 0.0], 0.0, [1.0, 1.0, 1.0], &pos, &idx);
        assert_eq!(st.behind_near, 2, "{st:?}");
        assert_eq!(st.on_screen, 0);
        assert_eq!(st.screen_ratio(), 0.0);
    }

    #[test]
    fn far_offscreen_quad_counts_as_offscreen() {
        let mvp = mvp_standard();
        let (pos, idx) = facing_quad();
        // 平移 500 个单位到视锥外（仍在相机前方）。
        let mut st = MeshStats::new();
        accumulate(&mut st, &mvp, [500.0, 0.0, 0.0], 0.0, [1.0, 1.0, 1.0], &pos, &idx);
        assert_eq!(st.offscreen, 2, "{st:?}");
        assert_eq!(st.on_screen, 0);
    }

    #[test]
    fn out_of_range_index_is_degenerate() {
        let mvp = mvp_standard();
        let (pos, _) = facing_quad();
        let idx = [0, 1, 99];
        let mut st = MeshStats::new();
        accumulate(&mut st, &mvp, [0.0, 0.0, 0.0], 0.0, [1.0, 1.0, 1.0], &pos, &idx);
        assert_eq!(st.tris, 1);
        assert_eq!(st.degenerate, 1);
    }

    #[test]
    fn json_line_carries_all_counters() {
        let mut st = MeshStats::new();
        st.tris = 12;
        st.backface = 3;
        let js = st.to_json();
        assert!(js.starts_with("{\"tris\":12"));
        assert!(js.contains("\"backface\":3"));
        assert!(js.contains("\"screen_ratio\":"));
        assert!(js.ends_with('}'));
    }
}
