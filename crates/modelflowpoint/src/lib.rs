//! modelflowpoint.dll：只做 `.bf` 模型段（MFP1）的解码与网格装配。
//!
//! **不含任何资产数据**：没有 `include_bytes!`、没有 `static` 顶点/索引表；
//! 所有几何都在 `mfp_volume_open` / `mfp_model_build` 时从 `.bf` 文件读入堆内存。
//!
//! C ABI 全部为 POD（指针 + 长度 + 数值），不跨 dll 传 Rust 结构。
//! 接口契约见 `docs/port/00-资产与产物架构.md` 第 4.3 节。
//!
//! 句柄：`mfp_volume_open` / `mfp_model_build` 返回非 0 u64；0 表示失败。
//! 卷关闭时其下已构建的模型句柄一并失效（解码副本随卷释放）。

use becf_assets::bf::{BfVolume, SegKind};
use becf_assets::model::{decode_models, scan_model_layout, MeshLayout};
use becf_assets::skin::{deform_normals, deform_positions, pose_skin_matrices};
use becf_assets::{
    decode_clips, decode_rig, AnimClip, CpuMesh, Rig, SkinWeight,
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};

pub mod runtime;

pub const MFP_VERSION: u32 = 1;
/// 蒙皮/动画 C ABI 版本（`mfp_skin_version`）。
pub const MFP_SKIN_VERSION: u32 = 1;

// 蒙皮 C ABI 错误码（0 成功；负数为错误；缓冲不足时返回所需 float/字节数）。
// 注：打开类接口按既有约定失败返回 0 句柄；-3/-99 保留给未来的显式错误返回与
// catch_unwind（catch_i32 当前内联 -99），故允许 dead_code。
#[allow(dead_code)]
const MFP_OK: i32 = 0;
#[allow(dead_code)]
const MFP_ERR_BAD_HANDLE: i32 = -1;
#[allow(dead_code)]
const MFP_ERR_NULL_ARG: i32 = -2;
#[allow(dead_code)]
const MFP_ERR_DECODE: i32 = -3;
#[allow(dead_code)]
const MFP_ERR_PANIC: i32 = -99;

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

// ---- 蒙皮/动画句柄（只读：解码后不再修改；无任何项目资产硬编码）----

struct RigEntry {
    rig: Rig,
}

struct ClipEntry {
    clips: Vec<AnimClip>,
    /// 当前选中的剪辑下标（句柄只读，选择在打开时确定）。
    selected: usize,
}

static RIGS: OnceLock<Mutex<HashMap<u64, RigEntry>>> = OnceLock::new();
static CLIPS: OnceLock<Mutex<HashMap<u64, ClipEntry>>> = OnceLock::new();
/// 骨骼/剪辑共用同一 ID 空间：保证通用 `mfp_skin_close` 不会因两类句柄
/// 各自从 1 编号而撞号、误关另一类仍在使用的句柄。
static NEXT_SKIN_HANDLE: AtomicU64 = AtomicU64::new(1);

fn rigs() -> MutexGuard<'static, HashMap<u64, RigEntry>> {
    RIGS.get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn clips() -> MutexGuard<'static, HashMap<u64, ClipEntry>> {
    CLIPS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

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

// ================= 蒙皮 / 动画 C ABI（阶段一，level 规范 §15.1 v1） =================
//
// 边界（§15.2）：
// - 无状态算法唯一实现在 becf_assets::skin；本文件只做 SKN1/ANM1 解码、
//   卷段读取、句柄持有与 C 指针/缓冲编组，不复制矩阵/插值/LBS 逻辑。
// - 句柄只读：Rig/Clip 解码后不再变更；不内嵌任何资产名/关节数/clip 名，
//   项目数据由调用方从 .level 的 skin/<id>、anim/<id>/<clip> 经卷段传入。
// - 所有导出均 catch_unwind，panic 不穿过 FFI；错误用负码返回。
// - 打开类接口失败统一返回 0 句柄（段不存在/CRC 错/解码失败）；
//   调用类接口坏句柄/越界返回 -1，空指针返回 -2，数据非法返回 -3。

/// 蒙皮 ABI 版本号。
#[no_mangle]
pub extern "C" fn mfp_skin_version() -> u32 {
    MFP_SKIN_VERSION
}

/// 剪辑信息 POD（§15.1 `MfpClipInfo`）。
///
/// `name` 为调用方持有的内联缓冲（UTF-8，不含 NUL）；`name_len` 为字节数。
/// 名称超过 127 字节时截断（当前项目剪辑名均远短于此）。
#[repr(C)]
#[derive(Clone, Copy)]
pub struct MfpClipInfo {
    pub name: [u8; 128],
    pub name_len: u32,
    pub duration: f32,
    pub channels: u32,
    /// 该句柄当前选中的剪辑在 ANM1 段内的下标（单剪辑段恒为 0）。
    pub clip_index: u32,
}

impl MfpClipInfo {
    fn from_clip(clip: &AnimClip, clip_index: u32) -> Self {
        let mut name = [0u8; 128];
        let bytes = clip.name.as_bytes();
        let n = bytes.len().min(name.len());
        name[..n].copy_from_slice(&bytes[..n]);
        MfpClipInfo {
            name,
            name_len: n as u32,
            duration: clip.duration,
            channels: clip.channels.len() as u32,
            clip_index,
        }
    }
}

/// 读取卷内指定段的原始字节（复制出卷锁）。段越界/读取失败返回 None。
fn segment_bytes(h_volume: u64, seg_idx: u32) -> Option<Vec<u8>> {
    let vols = volumes();
    let entry = vols.get(&h_volume)?;
    let idx = seg_idx as usize;
    if idx >= entry.vol.seg_count() {
        return None;
    }
    entry.vol.segment_bytes(idx).ok().map(|b| b.to_vec())
}

/// 从卷段打开 SKN1 骨骼句柄。`h_volume` 为 `mfp_volume_open` 返回的卷，
/// `seg_idx` 为 `.bf`/`.level` 段表索引。段缺失/CRC 错/解码失败返回 0。
#[no_mangle]
pub extern "C" fn mfp_rig_open(h_volume: u64, seg_idx: u32) -> u64 {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> u64 {
        let Some(bytes) = segment_bytes(h_volume, seg_idx) else {
            return 0;
        };
        let Ok(rig) = decode_rig(&bytes) else {
            return 0;
        };
        let handle = NEXT_SKIN_HANDLE.fetch_add(1, Ordering::Relaxed);
        rigs().insert(handle, RigEntry { rig });
        handle
    }))
    .unwrap_or(0)
}

/// 骨骼信息：关节数与父索引数组长度（每关节一个父，二者相等）。
/// 任一输出指针为空返回 -2；坏句柄返回 -1。
#[no_mangle]
pub extern "C" fn mfp_rig_info(
    rig: u64,
    out_joints: *mut u32,
    out_parents_len: *mut u32,
) -> i32 {
    catch_i32(|| {
        if out_joints.is_null() || out_parents_len.is_null() {
            return MFP_ERR_NULL_ARG;
        }
        let rig_guard = rigs();
        let Some(entry) = rig_guard.get(&rig) else {
            return MFP_ERR_BAD_HANDLE;
        };
        let n = entry.rig.joints.len() as u32;
        unsafe {
            *out_joints = n;
            *out_parents_len = n;
        }
        MFP_OK
    })
}

/// 从卷段打开 ANM1 剪辑集合，并选中段内第 `clip_index` 个剪辑。
///
/// `.level` 的 `anim/<id>/<clip>` 通常一段一剪辑（index=0）；烘焙 `.bf` 的
/// ANM1 段可能含多个剪辑，此时用 [`mfp_clip_open_at`] 选择。段缺失/解码失败/
/// 下标越界返回 0。
fn open_clip_at(h_volume: u64, seg_idx: u32, clip_index: u32) -> u64 {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> u64 {
        let Some(bytes) = segment_bytes(h_volume, seg_idx) else {
            return 0;
        };
        let Ok(decoded) = decode_clips(&bytes) else {
            return 0;
        };
        if clip_index as usize >= decoded.len() {
            return 0;
        }
        let handle = NEXT_SKIN_HANDLE.fetch_add(1, Ordering::Relaxed);
        clips().insert(
            handle,
            ClipEntry {
                clips: decoded,
                selected: clip_index as usize,
            },
        );
        handle
    }))
    .unwrap_or(0)
}

/// 打开卷段内第 0 个剪辑（§15.1 标准入口）。
#[no_mangle]
pub extern "C" fn mfp_clip_open(h_volume: u64, seg_idx: u32) -> u64 {
    open_clip_at(h_volume, seg_idx, 0)
}

/// 打开卷段内指定下标的剪辑（多剪辑 ANM1 段的扩展入口）。
#[no_mangle]
pub extern "C" fn mfp_clip_open_at(h_volume: u64, seg_idx: u32, clip_index: u32) -> u64 {
    open_clip_at(h_volume, seg_idx, clip_index)
}

/// 该 ANM1 段内的剪辑总数。坏句柄返回 0。
#[no_mangle]
pub extern "C" fn mfp_clip_count(clip: u64) -> u32 {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        clips()
            .get(&clip)
            .map(|e| e.clips.len() as u32)
            .unwrap_or(0)
    }))
    .unwrap_or(0)
}

/// 查询当前选中剪辑的名称/时长/通道数（§15.1 `MfpClipInfo`）。
/// `out` 为空返回 -2；坏句柄返回 -1。
#[no_mangle]
pub extern "C" fn mfp_clip_info(clip: u64, out: *mut MfpClipInfo) -> i32 {
    catch_i32(|| {
        if out.is_null() {
            return MFP_ERR_NULL_ARG;
        }
        let clip_guard = clips();
        let Some(entry) = clip_guard.get(&clip) else {
            return MFP_ERR_BAD_HANDLE;
        };
        let Some(clip_data) = entry.clips.get(entry.selected) else {
            return MFP_ERR_BAD_HANDLE;
        };
        unsafe {
            *out = MfpClipInfo::from_clip(clip_data, entry.selected as u32);
        }
        MFP_OK
    })
}

/// 在锁内计算某时刻的蒙皮矩阵（列主序 4x4，`G·IBM`）。
///
/// `clip=0` 表示绑定姿态；否则使用剪辑句柄当前选中的剪辑。
/// 固定 rigs→clips 加锁顺序，避免反向加锁死锁。坏句柄/越界返回 None。
fn compute_skin_mats(rig: u64, clip: u64, t: f32) -> Option<Vec<[f32; 16]>> {
    let rig_guard = rigs();
    let rig_entry = rig_guard.get(&rig)?;
    if clip == 0 {
        Some(pose_skin_matrices(&rig_entry.rig, None, t))
    } else {
        let clip_guard = clips();
        let clip_entry = clip_guard.get(&clip)?;
        let clip_data = clip_entry.clips.get(clip_entry.selected)?;
        Some(pose_skin_matrices(
            &rig_entry.rig,
            Some(clip_data),
            t,
        ))
    }
}

/// 计算某时刻的**蒙皮矩阵**（列主序 4x4，`G·IBM`），写入 `out`。
///
/// 调用方按 `mfp_rig_info` 得到的关节数分配 `joints*16` 个 f32（§15.1）。
/// `clip=0` 返回绑定姿态；`t` 的循环/暂停/混合由引擎负责，DLL 只做纯函数采样。
/// 成功返回 0；`out` 为空 -2；坏句柄/越界 -1。
#[no_mangle]
pub extern "C" fn mfp_pose_eval(
    rig: u64,
    clip: u64,
    t: f32,
    out: *mut f32,
) -> i32 {
    catch_i32(|| {
        if out.is_null() {
            return MFP_ERR_NULL_ARG;
        }
        let Some(mats) = compute_skin_mats(rig, clip, t) else {
            return MFP_ERR_BAD_HANDLE;
        };
        unsafe {
            for (i, m) in mats.iter().enumerate() {
                for k in 0..16 {
                    *out.add(i * 16 + k) = m[k];
                }
            }
        }
        MFP_OK
    })
}

/// 对一批顶点做 4 权重 LBS 蒙皮（内部完成姿态采样 + 蒙皮矩阵 + 变形）。
///
/// 输入均为紧凑数组（§15.1）：
/// - `positions`：`vertex_count*3` f32（绑定姿态位置）；
/// - `normals`：`vertex_count*3` f32，可为空；当 `out_normals` 非空时必须非空；
/// - `joints`：`vertex_count*4` u16（每顶点 4 个关节下标）；
/// - `weights`：`vertex_count*4` u8（0..=255，内部归一化到 0..=1）；
/// - `out_positions`：`vertex_count*3` f32，调用方分配；
/// - `out_normals`：`vertex_count*3` f32，可为空；非空时同步输出变形法线。
///
/// `clip=0` 表示绑定姿态。成功返回 0；坏句柄/越界 -1；空指针 -2；
/// `vertex_count=0` 直接返回 0。
#[no_mangle]
pub extern "C" fn mfp_skin_apply(
    rig: u64,
    clip: u64,
    t: f32,
    positions: *const f32,
    normals: *const f32,
    joints: *const u16,
    weights: *const u8,
    vertex_count: u32,
    out_positions: *mut f32,
    out_normals: *mut f32,
) -> i32 {
    catch_i32(|| {
        let n = vertex_count as usize;
        if n == 0 {
            return MFP_OK;
        }
        if positions.is_null()
            || joints.is_null()
            || weights.is_null()
            || out_positions.is_null()
        {
            return MFP_ERR_NULL_ARG;
        }
        let want_normals = !out_normals.is_null();
        if want_normals && normals.is_null() {
            return MFP_ERR_NULL_ARG;
        }

        let Some(mats) = compute_skin_mats(rig, clip, t) else {
            return MFP_ERR_BAD_HANDLE;
        };

        let mut pos = Vec::with_capacity(n);
        let mut nrm = Vec::with_capacity(n);
        let mut skin = Vec::with_capacity(n);
        unsafe {
            for i in 0..n {
                pos.push([
                    *positions.add(i * 3),
                    *positions.add(i * 3 + 1),
                    *positions.add(i * 3 + 2),
                ]);
                if want_normals {
                    nrm.push([
                        *normals.add(i * 3),
                        *normals.add(i * 3 + 1),
                        *normals.add(i * 3 + 2),
                    ]);
                }
                let j = [
                    *joints.add(i * 4),
                    *joints.add(i * 4 + 1),
                    *joints.add(i * 4 + 2),
                    *joints.add(i * 4 + 3),
                ];
                let w = [
                    *weights.add(i * 4) as f32 / 255.0,
                    *weights.add(i * 4 + 1) as f32 / 255.0,
                    *weights.add(i * 4 + 2) as f32 / 255.0,
                    *weights.add(i * 4 + 3) as f32 / 255.0,
                ];
                skin.push(SkinWeight { joints: j, weights: w });
            }
        }

        let deformed = deform_positions(&pos, &skin, &mats);
        unsafe {
            for (i, p) in deformed.iter().enumerate() {
                *out_positions.add(i * 3) = p[0];
                *out_positions.add(i * 3 + 1) = p[1];
                *out_positions.add(i * 3 + 2) = p[2];
            }
        }

        if want_normals {
            let deformed_n = deform_normals(&nrm, &skin, &mats);
            unsafe {
                for (i, v) in deformed_n.iter().enumerate() {
                    *out_normals.add(i * 3) = v[0];
                    *out_normals.add(i * 3 + 1) = v[1];
                    *out_normals.add(i * 3 + 2) = v[2];
                }
            }
        }
        MFP_OK
    })
}

/// 释放姿态求值句柄（§15.1）。
///
/// 当前 `mfp_pose_eval` 直接写入调用方分配的矩阵缓冲，DLL 不持有姿态对象，
/// 因此本函数为幂等空操作（恒返回 0）；保留导出以匹配 ABI 契约，未来若引入
/// 延迟姿态句柄可在此释放。
#[no_mangle]
pub extern "C" fn mfp_pose_release(_pose: u64) -> i32 {
    MFP_OK
}

/// 关闭骨骼句柄。返回 0 成功，-1 坏句柄。
#[no_mangle]
pub extern "C" fn mfp_rig_close(rig: u64) -> i32 {
    catch_i32(|| {
        if rigs().remove(&rig).is_some() {
            MFP_OK
        } else {
            MFP_ERR_BAD_HANDLE
        }
    })
}

/// 关闭剪辑集合句柄。返回 0 成功，-1 坏句柄。
#[no_mangle]
pub extern "C" fn mfp_clip_close(clip_set: u64) -> i32 {
    catch_i32(|| {
        if clips().remove(&clip_set).is_some() {
            MFP_OK
        } else {
            MFP_ERR_BAD_HANDLE
        }
    })
}

/// 通用关闭：先按骨骼句柄、再按剪辑句柄查找并释放。
#[no_mangle]
pub extern "C" fn mfp_skin_close(handle: u64) -> i32 {
    if mfp_rig_close(handle) == MFP_OK {
        return MFP_OK;
    }
    mfp_clip_close(handle)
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

    fn sample_rig_and_clip() -> (becf_assets::Rig, becf_assets::AnimClip) {
        use becf_assets::{AnimChannel, AnimPath, Interpolation, Joint};
        let rig = becf_assets::Rig {
            joints: vec![
                Joint {
                    name: "root".into(),
                    parent: -1,
                    translation: [0.0, 0.0, 0.0],
                    rotation: [0.0, 0.0, 0.0, 1.0],
                    scale: [1.0; 3],
                    ibm: becf_assets::skin::identity4(),
                },
                Joint {
                    name: "child".into(),
                    parent: 0,
                    translation: [0.0, 1.0, 0.0],
                    rotation: [0.0, 0.0, 0.0, 1.0],
                    scale: [1.0; 3],
                    ibm: becf_assets::skin::identity4(),
                },
            ],
        };
        let clip = becf_assets::AnimClip {
            name: "probe_clip".into(),
            duration: 1.0,
            channels: vec![AnimChannel {
                joint: 1,
                path: AnimPath::Rotation,
                interpolation: Interpolation::Linear,
                times: vec![0.0, 1.0],
                values: vec![0.0, 0.0, 0.0, 1.0, 0.0, 0.70710678, 0.0, 0.70710678],
            }],
        };
        (rig, clip)
    }

    #[test]
    fn skin_abi_matches_shared_core_within_1e5() {
        use becf_assets::skin::{deform_normals, deform_positions, pose_skin_matrices};
        use becf_assets::{encode_clips, encode_rig, SkinWeight};

        let (rig, clip) = sample_rig_and_clip();
        let rig_bytes = encode_rig(&rig);
        let clip_bytes = encode_clips(std::slice::from_ref(&clip));

        // 写一个含 SKN1/ANM1 两段的临时卷，走 §15.1 的 volume+seg 打开路径。
        let mut w = BfWriter::new();
        w.add_segment(SegKind::Unknown, "skin/test", rig_bytes);
        w.add_segment(SegKind::Anim, "anim/test", clip_bytes);
        let dir = std::env::temp_dir().join(format!("mfp_skin_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bf_path = dir.join("skin.bf");
        w.finish(&bf_path).unwrap();
        let path_bytes = bf_path.to_string_lossy().as_bytes().to_vec();
        let vol = mfp_volume_open(path_bytes.as_ptr(), path_bytes.len());
        assert_ne!(vol, 0);

        let rh = mfp_rig_open(vol, 0);
        assert_ne!(rh, 0, "SKN1 段打开失败");
        let ch = mfp_clip_open(vol, 1);
        assert_ne!(ch, 0, "ANM1 段打开失败");

        // info：关节数 + 父数组长度；MfpClipInfo 名称/时长/通道/下标。
        let mut joints = 0u32;
        let mut parents = 0u32;
        assert_eq!(mfp_rig_info(rh, &mut joints, &mut parents), 0);
        assert_eq!(joints, 2);
        assert_eq!(parents, 2);
        let mut info = MfpClipInfo {
            name: [0u8; 128],
            name_len: 0,
            duration: 0.0,
            channels: 0,
            clip_index: 0,
        };
        assert_eq!(mfp_clip_info(ch, &mut info), 0);
        assert_eq!(info.name_len, 10);
        assert_eq!(&info.name[..10], b"probe_clip");
        assert!((info.duration - 1.0).abs() < 1e-6);
        assert_eq!(info.channels, 1);
        assert_eq!(info.clip_index, 0);
        assert_eq!(mfp_clip_count(ch), 1);

        // 越界段打开返回 0（对应“删掉 skin/anim 段”的明确失败，不崩溃）。
        assert_eq!(mfp_rig_open(vol, 99), 0);
        assert_eq!(mfp_clip_open(vol, 99), 0);

        // 顶点/法线输入：u8 权重（255=1.0），与内核 f32 权重同源。
        let positions = vec![[1.0f32, 2.0, 3.0], [0.0, 1.0, 0.0]];
        let normals = vec![[0.0f32, 0.0, 1.0], [1.0, 0.0, 0.0]];
        let joint_idx: Vec<u16> = vec![1, 0, 0, 0, 1, 0, 0, 0];
        let weights_u8: Vec<u8> = vec![255, 0, 0, 0, 255, 0, 0, 0];
        let skins = vec![
            SkinWeight { joints: [1, 0, 0, 0], weights: [1.0, 0.0, 0.0, 0.0] },
            SkinWeight { joints: [1, 0, 0, 0], weights: [1.0, 0.0, 0.0, 0.0] },
        ];

        let mut out_pos = vec![0f32; 6];
        let mut out_nrm = vec![0f32; 6];
        // 多时刻：t=0 首帧近单位四元数曾因 slerp 归一化漏 w 被放大，
        // 必须在 C ABI 路径上锁定；0.6 为常规插值，1.2 覆盖循环中段。
        for t in [0.0f32, 0.6, 1.2] {
            let mut mats = vec![0f32; 32];
            assert_eq!(mfp_pose_eval(rh, ch, t, mats.as_mut_ptr()), 0, "t={t}");
            let expected = pose_skin_matrices(&rig, Some(&clip), t);
            for (i, m) in expected.iter().enumerate() {
                for k in 0..16 {
                    assert!(
                        (mats[i * 16 + k] - m[k]).abs() <= 1e-5,
                        "t={t} matrix joint {i} slot {k}"
                    );
                }
            }

            let rc = mfp_skin_apply(
                rh, ch, t,
                positions.as_ptr() as *const f32,
                normals.as_ptr() as *const f32,
                joint_idx.as_ptr(),
                weights_u8.as_ptr(),
                2,
                out_pos.as_mut_ptr(),
                out_nrm.as_mut_ptr(),
            );
            assert_eq!(rc, 0, "t={t}");
            let expected_pos = deform_positions(&positions, &skins, &expected);
            let expected_nrm = deform_normals(&normals, &skins, &expected);
            for i in 0..2 {
                for k in 0..3 {
                    assert!(
                        (out_pos[i * 3 + k] - expected_pos[i][k]).abs() <= 1e-5,
                        "t={t} vertex {i} axis {k}"
                    );
                    assert!(
                        (out_nrm[i * 3 + k] - expected_nrm[i][k]).abs() <= 1e-5,
                        "t={t} normal {i} axis {k}"
                    );
                }
            }
        }

        // 绑定姿态（clip=0）也能求值。
        let mut bind = vec![0f32; 32];
        assert_eq!(mfp_pose_eval(rh, 0, 0.0, bind.as_mut_ptr()), 0);

        // 错误路径不 panic：坏句柄 -1、空指针 -2、零顶点直接 0。
        let mut dummy = 0u32;
        assert_eq!(mfp_rig_info(999, &mut dummy, &mut dummy), -1);
        assert_eq!(mfp_clip_info(ch, std::ptr::null_mut()), -2);
        assert_eq!(mfp_pose_eval(999, 0, 0.0, bind.as_mut_ptr()), -1);
        assert_eq!(
            mfp_skin_apply(
                999, 0, 0.0,
                positions.as_ptr() as *const f32,
                std::ptr::null(),
                joint_idx.as_ptr(),
                weights_u8.as_ptr(),
                2,
                out_pos.as_mut_ptr(),
                std::ptr::null_mut(),
            ),
            -1
        );
        assert_eq!(
            mfp_skin_apply(
                rh, ch, 0.0,
                positions.as_ptr() as *const f32,
                std::ptr::null(),
                joint_idx.as_ptr(),
                weights_u8.as_ptr(),
                0,
                out_pos.as_mut_ptr(),
                std::ptr::null_mut(),
            ),
            0
        );

        // 关闭：通用 close 与专用 close；重复关闭返回 -1；卷关闭。
        assert_eq!(mfp_pose_release(0), 0);
        assert_eq!(mfp_skin_close(ch), 0);
        assert_eq!(mfp_rig_close(rh), 0);
        assert_eq!(mfp_rig_close(rh), -1);
        assert_eq!(mfp_volume_close(vol), 0);
        let _ = std::fs::remove_file(&bf_path);
    }

    /// 硬口径验收：同一真实 SKN1/ANM1、同一 t，DLL C ABI 与引擎共享内核
    /// 的关节矩阵/顶点结果一致（1e-5）。资产缺失（CI/他机）时跳过。
    /// 可用环境变量 BECF_RIG_BF 指定 elaina_rig.bf 路径。
    #[test]
    fn real_elaina_bf_engine_dll_agree_within_1e5() {
        use becf_assets::{decode_clips, decode_models, decode_rig, BfVolume, SegKind};

        let path = std::env::var("BECF_RIG_BF")
            .ok()
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                std::path::PathBuf::from(
                    "../../docs/port/资产验收-20261211/bake/elaina_rig.bf",
                )
            });
        if !path.is_file() {
            eprintln!("[skip] 真实资产不存在，跳过引擎↔DLL 一致性：{}", path.display());
            return;
        }

        // 先用 Rust 侧卷扫描定位段索引与 Idle_Loop 的段内下标（DLL 只按段打开）。
        let scan = BfVolume::open(path.to_str().expect("bf 路径为 UTF-8"))
            .expect("BfVolume::open");
        let mut skin_seg: Option<u32> = None;
        let mut model_bytes: Vec<Vec<u8>> = Vec::new();
        // ANM1 可能分多段；记录含 Idle_Loop 的那一段、段内下标与剪辑本体。
        let mut idle_anim: Option<(u32, usize, becf_assets::AnimClip)> = None;
        for (idx, seg) in scan.segments.iter().enumerate() {
            let Ok(b) = scan.segment_bytes(idx) else { continue };
            let name = seg.name.as_str();
            let is_skin = name.starts_with("skin/") || b.starts_with(b"SKN1");
            let is_anim = name.starts_with("anim/") || b.starts_with(b"ANM1");
            if is_skin {
                skin_seg = Some(idx as u32);
            }
            if is_anim {
                if let Ok(cs) = decode_clips(&b) {
                    if let Some((li, c)) = cs
                        .into_iter()
                        .enumerate()
                        .find(|(_, c)| c.name == "Idle_Loop")
                    {
                        idle_anim = Some((idx as u32, li, c));
                    }
                }
            }
            if seg.kind == SegKind::Model || b.starts_with(b"MFP1") {
                model_bytes.push(b.to_vec());
            }
        }
        let skin_seg = skin_seg.expect("SKN1 段");
        let (anim_seg, clip_idx, idle_clip) = idle_anim.expect("含 Idle_Loop 的 ANM1 段");
        let rig_b = scan.segment_bytes(skin_seg as usize).expect("SKN1 字节");
        let rig = decode_rig(&rig_b).expect("decode_rig");

        // 找第一个带权重且长度匹配的网格。
        let mut chosen: Option<(Vec<[f32; 3]>, Vec<becf_assets::SkinWeight>)> = None;
        for mb in &model_bytes {
            if let Ok(ms) = decode_models(mb) {
                for m in ms {
                    if !m.skins.is_empty() && m.skins.len() == m.positions.len() {
                        chosen = Some((m.positions, m.skins));
                        break;
                    }
                }
            }
            if chosen.is_some() {
                break;
            }
        }
        let (positions, skins_f32) = chosen.expect("至少一个带皮网格");
        let vcount = positions.len();
        let mut pos_flat = Vec::with_capacity(vcount * 3);
        for p in &positions {
            pos_flat.extend_from_slice(p);
        }
        let mut joint_flat = Vec::with_capacity(vcount * 4);
        let mut weight_u8 = Vec::with_capacity(vcount * 4);
        // DLL 输入为 u8 归一化权重；内核侧用同一组量化后的 f32 权重对比，
        // 保证“同一输入”，容差 1e-5。
        let mut skins_q = Vec::with_capacity(vcount);
        for s in &skins_f32 {
            joint_flat.extend_from_slice(&s.joints);
            let mut q = [0u8; 4];
            let mut wf = [0.0f32; 4];
            for k in 0..4 {
                let qv = (s.weights[k] * 255.0).round().clamp(0.0, 255.0) as u8;
                q[k] = qv;
                wf[k] = qv as f32 / 255.0;
            }
            weight_u8.extend_from_slice(&q);
            skins_q.push(becf_assets::SkinWeight {
                joints: s.joints,
                weights: wf,
            });
        }

        // 通过 DLL 卷句柄 + 段索引打开（§15.1 标准路径）。
        let path_bytes = path.to_string_lossy().as_bytes().to_vec();
        let hvol = mfp_volume_open(path_bytes.as_ptr(), path_bytes.len());
        assert_ne!(hvol, 0, "mfp_volume_open");
        let rh = mfp_rig_open(hvol, skin_seg);
        assert_ne!(rh, 0, "mfp_rig_open");
        let ch = mfp_clip_open_at(hvol, anim_seg, clip_idx as u32);
        assert_ne!(ch, 0, "mfp_clip_open_at");
        let mut joint_count = 0u32;
        let mut parents_len = 0u32;
        assert_eq!(mfp_rig_info(rh, &mut joint_count, &mut parents_len), 0);
        assert_eq!(joint_count as usize, rig.joints.len());
        assert_eq!(parents_len as usize, rig.joints.len());

        for t in [0.0f32, 0.6, 1.2] {
            let mut mats = vec![0f32; rig.joints.len() * 16];
            assert_eq!(mfp_pose_eval(rh, ch, t, mats.as_mut_ptr()), 0, "t={t}");
            let core = pose_skin_matrices(&rig, Some(&idle_clip), t);
            assert_eq!(core.len(), rig.joints.len());
            let mut max_mat_diff = 0.0f32;
            for j in 0..core.len() {
                for k in 0..16 {
                    let d = (mats[j * 16 + k] - core[j][k]).abs();
                    if d > max_mat_diff {
                        max_mat_diff = d;
                    }
                    assert!(
                        d <= 1e-5,
                        "t={t} joint {j} slot {k}: d={d} c={} core={}",
                        mats[j * 16 + k],
                        core[j][k]
                    );
                }
            }

            let mut out = vec![0f32; vcount * 3];
            let rc = mfp_skin_apply(
                rh,
                ch,
                t,
                pos_flat.as_ptr(),
                std::ptr::null(),
                joint_flat.as_ptr(),
                weight_u8.as_ptr(),
                vcount as u32,
                out.as_mut_ptr(),
                std::ptr::null_mut(),
            );
            assert_eq!(rc, 0, "mfp_skin_apply t={t}");
            let core_pos = deform_positions(&positions, &skins_q, &core);
            let mut max_vtx_diff = 0.0f32;
            for i in 0..vcount {
                for k in 0..3 {
                    let d = (out[i * 3 + k] - core_pos[i][k]).abs();
                    if d > max_vtx_diff {
                        max_vtx_diff = d;
                    }
                    assert!(
                        d <= 1e-5,
                        "t={t} vertex {i} axis {k}: d={d} c={} core={}",
                        out[i * 3 + k],
                        core_pos[i][k]
                    );
                }
            }
            eprintln!(
                "[real] t={t:.2} joints={} verts={vcount} max_matrix_diff={max_mat_diff:.2e} max_vertex_diff={max_vtx_diff:.2e}",
                rig.joints.len()
            );
        }

        assert_eq!(mfp_skin_close(ch), 0);
        assert_eq!(mfp_rig_close(rh), 0);
        assert_eq!(mfp_volume_close(hvol), 0);
    }
}
