//! modelflowpoint.dll：只做 `.bf` 模型段（MFP1）的解码与网格装配。
//!
//! **不含任何资产数据**：没有 `include_bytes!`、没有 `static` 顶点/索引表；
//! 所有几何都在 `mfp_volume_open` / `mfp_model_build` 时从 `.bf` 文件读入堆内存。
//!
//! C ABI 全部为 POD（指针 + 长度 + 数值），不跨 dll 传 Rust 结构。
//! 接口契约见 `资产与产物格式` 第 4.3 节。
//!
//! 句柄：`mfp_volume_open` / `mfp_model_build` 返回非 0 u64；0 表示失败。
//! 卷关闭时其下已构建的模型句柄一并失效（解码副本随卷释放）。

use becf_assets::bf::{BfVolume, SegKind};
use becf_assets::model::{decode_models, scan_model_layout, MeshLayout};
use becf_assets::CpuMesh;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};

pub const MFP_VERSION: u32 = 1;

/// 网格信息 POD（与 00 文档 4.3 的 MfpMeshInfo 对应）。
///
/// `name_off` / `name_len` 是网格名 UTF-8 字节在**该模型 MFP1 负载**中的
/// 偏移与长度（名称在负载内的长度前缀之后）。需要名字字符串时调用
/// [`mfp_mesh_name`] 拷贝；C 侧也可直接用 `mfp_mesh_name` 取。
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct MfpMeshInfo {
    pub name_off: u32,
    pub name_len: u32,
    pub vtx: u32,
    pub idx: u32,
    pub bounds: [f32; 6],
}

struct VolumeEntry {
    #[allow(dead_code)]
    path: String,
    vol: BfVolume,
    /// 卷内 Model 段的段索引（按段表顺序）。
    model_segs: Vec<u32>,
}

struct ModelEntry {
    meshes: Vec<CpuMesh>,
    layouts: Vec<MeshLayout>,
    /// 原始 MFP1 负载（name_off 指向其中）。
    payload: Vec<u8>,
    volume: u64,
}

static VOLUMES: OnceLock<Mutex<HashMap<u64, VolumeEntry>>> = OnceLock::new();
static MODELS: OnceLock<Mutex<HashMap<u64, ModelEntry>>> = OnceLock::new();
static NEXT_VOL: AtomicU64 = AtomicU64::new(1);
static NEXT_MODEL: AtomicU64 = AtomicU64::new(1);

fn volumes() -> MutexGuard<'static, HashMap<u64, VolumeEntry>> {
    VOLUMES
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn models() -> MutexGuard<'static, HashMap<u64, ModelEntry>> {
    MODELS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// 把 C 侧 `(ptr,len)` 解释为 UTF-8 路径。
unsafe fn path_from_c(ptr: *const u8, len: usize) -> Option<String> {
    if ptr.is_null() || len == 0 {
        return None;
    }
    let bytes = std::slice::from_raw_parts(ptr, len);
    // 容忍 C 字符串末尾的 NUL。
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    std::str::from_utf8(&bytes[..end]).ok().map(str::to_owned)
}

/// 捕获 panic，防止 unwind 穿过 extern "C" 边界（release 为 abort，
/// 这里主要保护 dev/test 与未来切换）。
fn catch_i32<F: FnOnce() -> i32>(f: F) -> i32 {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(v) => v,
        Err(_) => -99,
    }
}

// ---------------- 导出 ----------------

#[no_mangle]
pub extern "C" fn mfp_version() -> u32 {
    MFP_VERSION
}

/// 打开一个 `.bf` 卷；返回卷句柄，0 表示失败。
#[no_mangle]
pub extern "C" fn mfp_volume_open(path: *const u8, len: usize) -> u64 {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> u64 {
        let Some(path) = (unsafe { path_from_c(path, len) }) else {
            return 0;
        };
        let Ok(vol) = BfVolume::open(&path) else {
            return 0;
        };
        let model_segs = vol
            .segments
            .iter()
            .enumerate()
            .filter(|(_, s)| s.kind == SegKind::Model)
            .map(|(i, _)| i as u32)
            .collect::<Vec<_>>();
        let handle = NEXT_VOL.fetch_add(1, Ordering::Relaxed);
        volumes().insert(
            handle,
            VolumeEntry {
                path,
                vol,
                model_segs,
            },
        );
        handle
    }));
    result.unwrap_or(0)
}

/// 关闭卷；同时释放该卷构建出的全部模型句柄。返回 0 成功，-1 坏句柄。
#[no_mangle]
pub extern "C" fn mfp_volume_close(h: u64) -> i32 {
    catch_i32(|| {
        if h == 0 {
            return -1;
        }
        let removed = volumes().remove(&h).is_some();
        if !removed {
            return -1;
        }
        // 释放属于该卷的模型。
        models().retain(|_, m| m.volume != h);
        0
    })
}

/// 卷内 Model 段数量。坏句柄返回 0。
#[no_mangle]
pub extern "C" fn mfp_model_count(h: u64) -> u32 {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        volumes()
            .get(&h)
            .map(|v| v.model_segs.len() as u32)
            .unwrap_or(0)
    }))
    .unwrap_or(0)
}

/// 按段索引构建模型（seg_idx 为 .bf 段表索引，不是 Model 段序号）。
/// 返回模型句柄，0 表示失败（段不存在/CRC 错/MFP1 解码失败）。
#[no_mangle]
pub extern "C" fn mfp_model_build(h: u64, seg_idx: u32) -> u64 {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> u64 {
        let payload = {
            let vols = volumes();
            let Some(entry) = vols.get(&h) else {
                return 0;
            };
            if seg_idx as usize >= entry.vol.seg_count() {
                return 0;
            }
            if entry.vol.segments[seg_idx as usize].kind != SegKind::Model {
                return 0;
            }
            let Ok(bytes) = entry.vol.segment_bytes(seg_idx as usize) else {
                return 0;
            };
            bytes.to_vec()
        };

        let Ok(meshes) = decode_models(&payload) else {
            return 0;
        };
        let Ok(layouts) = scan_model_layout(&payload) else {
            return 0;
        };

        let handle = NEXT_MODEL.fetch_add(1, Ordering::Relaxed);
        models().insert(
            handle,
            ModelEntry {
                meshes,
                layouts,
                payload,
                volume: h,
            },
        );
        handle
    }));
    result.unwrap_or(0)
}

/// 模型内网格数量。坏句柄返回 0。
#[no_mangle]
pub extern "C" fn mfp_mesh_count(m: u64) -> u32 {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        models()
            .get(&m)
            .map(|e| e.meshes.len() as u32)
            .unwrap_or(0)
    }))
    .unwrap_or(0)
}

/// 填充网格信息 POD。返回 0 成功，-1 坏模型/网格，-2 空 out。
#[no_mangle]
pub extern "C" fn mfp_mesh_info(m: u64, mesh: u32, out: *mut MfpMeshInfo) -> i32 {
    catch_i32(|| {
        if out.is_null() {
            return -2;
        }
        let models = models();
        let Some(entry) = models.get(&m) else {
            return -1;
        };
        let Some(layout) = entry.layouts.get(mesh as usize) else {
            return -1;
        };
        let info = MfpMeshInfo {
            name_off: layout.name_off,
            name_len: layout.name_len,
            vtx: layout.vertex_count,
            idx: layout.index_count,
            bounds: layout.bounds,
        };
        unsafe { *out = info };
        0
    })
}

/// 拷贝网格顶点数据。调用方按 `mfp_mesh_info` 的 vtx/idx 分配缓冲：
/// pos 3*vtx f32、nrm 3*vtx f32、uv 2*vtx f32、idx idx u32。
/// 任一指针为空返回 -2；坏句柄/网格返回 -1。
#[no_mangle]
pub extern "C" fn mfp_mesh_copy(
    m: u64,
    mesh: u32,
    pos: *mut f32,
    nrm: *mut f32,
    uv: *mut f32,
    idx: *mut u32,
) -> i32 {
    catch_i32(|| {
        if pos.is_null() || nrm.is_null() || uv.is_null() || idx.is_null() {
            return -2;
        }
        let models = models();
        let Some(entry) = models.get(&m) else {
            return -1;
        };
        let Some(mm) = entry.meshes.get(mesh as usize) else {
            return -1;
        };
        unsafe {
            for (i, p) in mm.positions.iter().enumerate() {
                *pos.add(i * 3) = p[0];
                *pos.add(i * 3 + 1) = p[1];
                *pos.add(i * 3 + 2) = p[2];
            }
            for (i, n) in mm.normals.iter().enumerate() {
                *nrm.add(i * 3) = n[0];
                *nrm.add(i * 3 + 1) = n[1];
                *nrm.add(i * 3 + 2) = n[2];
            }
            for (i, t) in mm.uvs.iter().enumerate() {
                *uv.add(i * 2) = t[0];
                *uv.add(i * 2 + 1) = t[1];
            }
            for (i, v) in mm.indices.iter().enumerate() {
                *idx.add(i) = *v;
            }
        }
        0
    })
}

/// 拷贝网格名（UTF-8，不含 NUL）。
///
/// - `buf` 为空或 `cap=0`：返回所需字节数（查询模式）；
/// - 缓冲足够：写入并返回写入字节数；
/// - 缓冲不足：返回 `-needed`（负值，绝对值为所需字节数）；
/// - 坏句柄/网格：-1。
#[no_mangle]
pub extern "C" fn mfp_mesh_name(
    m: u64,
    mesh: u32,
    buf: *mut u8,
    cap: usize,
) -> i32 {
    catch_i32(|| {
        let models = models();
        let Some(entry) = models.get(&m) else {
            return -1;
        };
        let Some(layout) = entry.layouts.get(mesh as usize) else {
            return -1;
        };
        let start = layout.name_off as usize;
        let len = layout.name_len as usize;
        let name = entry
            .payload
            .get(start..start + len)
            .unwrap_or(&[]);

        if buf.is_null() || cap == 0 {
            return len as i32;
        }
        if cap < len {
            return -(len as i32);
        }
        unsafe {
            std::ptr::copy_nonoverlapping(name.as_ptr(), buf, len);
        }
        len as i32
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use becf_assets::bf::{BfWriter, SegKind};
    use becf_assets::model::encode_models;
    use becf_assets::CpuMesh;
    use std::path::PathBuf;

    fn temp_bf() -> PathBuf {
        let mut w = BfWriter::new();
        let mesh = CpuMesh {
            name: "cube".into(),
            material: "mat".into(),
            positions: vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
            normals: vec![[0.0, 0.0, 1.0]; 3],
            uvs: vec![[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]],
            indices: vec![0, 1, 2],
            skins: vec![],
        };
        w.add_segment(SegKind::Model, "model/cube", encode_models(&[mesh]));
        let dir = std::env::temp_dir().join(format!("mfp_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("t.bf");
        w.finish(&p).unwrap();
        p
    }

    #[test]
    fn full_abi_flow() {
        let p = temp_bf();
        let path_bytes = p.to_string_lossy().as_bytes().to_vec();
        let h = mfp_volume_open(path_bytes.as_ptr(), path_bytes.len());
        assert_ne!(h, 0);
        assert_eq!(mfp_model_count(h), 1);

        let mh = mfp_model_build(h, 0);
        assert_ne!(mh, 0);
        assert_eq!(mfp_mesh_count(mh), 1);

        let mut info = MfpMeshInfo {
            name_off: 0,
            name_len: 0,
            vtx: 0,
            idx: 0,
            bounds: [0.0; 6],
        };
        assert_eq!(mfp_mesh_info(mh, 0, &mut info), 0);
        assert_eq!(info.vtx, 3);
        assert_eq!(info.idx, 3);
        assert_eq!(info.name_len, 4);

        let mut name = vec![0u8; 16];
        let n = mfp_mesh_name(mh, 0, name.as_mut_ptr(), name.len());
        assert_eq!(n, 4);
        assert_eq!(&name[..4], b"cube");

        let mut pos = vec![0f32; 9];
        let mut nrm = vec![0f32; 9];
        let mut uv = vec![0f32; 6];
        let mut idx = vec![0u32; 3];
        assert_eq!(
            mfp_mesh_copy(
                mh,
                0,
                pos.as_mut_ptr(),
                nrm.as_mut_ptr(),
                uv.as_mut_ptr(),
                idx.as_mut_ptr()
            ),
            0
        );
        assert_eq!(pos[3], 1.0);
        assert_eq!(idx, vec![0, 1, 2]);

        assert_eq!(mfp_volume_close(h), 0);
        assert_eq!(mfp_mesh_count(mh), 0); // 卷关闭后模型失效
        assert_eq!(mfp_volume_close(h), -1);
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn bad_handles_are_safe() {
        assert_eq!(mfp_model_count(999), 0);
        assert_eq!(mfp_mesh_count(999), 0);
        assert_eq!(mfp_volume_close(999), -1);
        assert_eq!(mfp_volume_open(std::ptr::null(), 0), 0);
    }
}
