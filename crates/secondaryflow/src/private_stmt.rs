//! 私有语句注册表：名字 → 回调。
//!
//! BECF 脚本 / 游戏层通过 `sf_private_stmt_invoke` 调用宿主能力（节点变换、
//! 对话通道、音效请求、纹理绑定、物理查询）。语句只做**通用机制**，
//! 不承载 engine 剧情 / 玩法判定：对话文本、触发条件都由游戏层持有。
//!
//! 跨 dll 只传 POD：[`SfValue`] 入参数组与 [`SfResultC`] 出参。
//! 字符串出参指向 SF 内部线程局部缓冲，仅在下一次 invoke 前有效，调用方应立即拷贝。

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use crate::node::{lock_graph, SfTransform};
use crate::physics::aabb_overlap;

/// 值类型：0=空，1=整数，2=浮点，3=字符串（UTF-8，不要求 NUL 结尾）。
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct SfValue {
    pub kind: u32,
    pub i: i64,
    pub f: f64,
    pub s: *const u8,
    pub slen: usize,
}

impl SfValue {
    pub const fn null() -> Self {
        Self {
            kind: 0,
            i: 0,
            f: 0.0,
            s: std::ptr::null(),
            slen: 0,
        }
    }
    pub fn integer(v: i64) -> Self {
        Self { kind: 1, i: v, f: 0.0, s: std::ptr::null(), slen: 0 }
    }
    pub fn real(v: f64) -> Self {
        Self { kind: 2, i: 0, f: v, s: std::ptr::null(), slen: 0 }
    }
}

/// invoke 出参。`code`：0 成功，负数为错误码；字符串指针仅本次调用有效。
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct SfResultC {
    pub code: i32,
    pub i: i64,
    pub f: f64,
    pub s: *const u8,
    pub slen: usize,
}

impl SfResultC {
    #[allow(dead_code)]
    fn ok() -> Self {
        Self { code: 0, i: 0, f: 0.0, s: std::ptr::null(), slen: 0 }
    }
    fn err(code: i32) -> Self {
        Self { code, i: 0, f: 0.0, s: std::ptr::null(), slen: 0 }
    }
}

/// 内部拥有字符串的参数（从 C 数组拷贝而来，不跨边界持有指针）。
#[derive(Clone, Debug)]
enum Arg {
    Null,
    Int(i64),
    Real(f64),
    Str(String),
}

impl Arg {
    fn as_i64(&self) -> i64 {
        match self {
            Arg::Int(v) => *v,
            Arg::Real(v) => *v as i64,
            Arg::Str(s) => s.parse().unwrap_or(0),
            Arg::Null => 0,
        }
    }
    fn as_f64(&self) -> f64 {
        match self {
            Arg::Real(v) => *v,
            Arg::Int(v) => *v as f64,
            Arg::Str(s) => s.parse().unwrap_or(0.0),
            Arg::Null => 0.0,
        }
    }
    fn as_str(&self) -> &str {
        match self {
            Arg::Str(s) => s.as_str(),
            _ => "",
        }
    }
}

#[derive(Default)]
struct StmtState {
    /// 对话通道：仅记录“是否打开 + 文本 id”，文本内容在游戏层。
    dialogue_open: bool,
    dialogue_id: String,
    /// 最近一次音效请求（音频后端未接入前只记录，不发声）。
    last_sfx: String,
    sfx_seq: u64,
    /// 纹理绑定记录：tex_id → 媒体卷/段（仅记录，实际像素由媒体层取）。
    tex_bindings: HashMap<i64, (u64, u32)>,
}

static STATE: OnceLock<Mutex<StmtState>> = OnceLock::new();

fn state() -> &'static Mutex<StmtState> {
    STATE.get_or_init(|| Mutex::new(StmtState::default()))
}

fn lock_state() -> std::sync::MutexGuard<'static, StmtState> {
    state().lock().unwrap_or_else(|e| e.into_inner())
}

type Handler = fn(&[Arg]) -> Result<(i64, f64, String), i32>;

fn registry() -> &'static [(String, Handler)] {
    static REG: OnceLock<Vec<(String, Handler)>> = OnceLock::new();
    REG.get_or_init(|| {
        vec![
            ("node_move".to_string(), h_node_move),
            ("node_set".to_string(), h_node_set),
            ("node_get".to_string(), h_node_get),
            ("dialogue_open".to_string(), h_dialogue_open),
            ("dialogue_close".to_string(), h_dialogue_close),
            ("dialogue_state".to_string(), h_dialogue_state),
            ("sfx_play".to_string(), h_sfx_play),
            ("tex_bind".to_string(), h_tex_bind),
            ("physics_overlap".to_string(), h_physics_overlap),
        ]
    })
}

// ── 具体语句 ──

fn h_node_move(args: &[Arg]) -> Result<(i64, f64, String), i32> {
    if args.len() < 5 {
        return Err(-1);
    }
    let id = args[0].as_i64() as u32;
    let t = SfTransform::new(
        args[1].as_f64() as f32,
        args[2].as_f64() as f32,
        args[3].as_f64() as f32,
        args[4].as_f64() as f32,
    );
    if lock_graph().set_transform(id, t) {
        Ok((0, 0.0, String::new()))
    } else {
        Err(-2)
    }
}

fn h_node_set(args: &[Arg]) -> Result<(i64, f64, String), i32> {
    if args.len() < 3 {
        return Err(-1);
    }
    let id = args[0].as_i64() as u32;
    let key = args[1].as_str();
    let value = args[2].as_str();
    if lock_graph().set_prop(id, key, value) {
        Ok((0, 0.0, String::new()))
    } else {
        Err(-2)
    }
}

fn h_node_get(args: &[Arg]) -> Result<(i64, f64, String), i32> {
    if args.len() < 2 {
        return Err(-1);
    }
    let id = args[0].as_i64() as u32;
    let key = args[1].as_str();
    match lock_graph().get_prop(id, key) {
        Some(v) => Ok((0, 0.0, v.to_string())),
        None => Err(-2),
    }
}

fn h_dialogue_open(args: &[Arg]) -> Result<(i64, f64, String), i32> {
    let id = args.first().map(|a| a.as_str()).unwrap_or("");
    let mut st = lock_state();
    st.dialogue_open = true;
    st.dialogue_id = id.to_string();
    Ok((0, 0.0, String::new()))
}

fn h_dialogue_close(_args: &[Arg]) -> Result<(i64, f64, String), i32> {
    let mut st = lock_state();
    st.dialogue_open = false;
    st.dialogue_id.clear();
    Ok((0, 0.0, String::new()))
}

fn h_dialogue_state(_args: &[Arg]) -> Result<(i64, f64, String), i32> {
    let st = lock_state();
    Ok((if st.dialogue_open { 1 } else { 0 }, 0.0, st.dialogue_id.clone()))
}

fn h_sfx_play(args: &[Arg]) -> Result<(i64, f64, String), i32> {
    // M1.3 无音频后端：记录请求并返回成功（不 panic、不假装出声）。
    let name = args.first().map(|a| a.as_str()).unwrap_or("");
    let mut st = lock_state();
    st.last_sfx = name.to_string();
    st.sfx_seq = st.sfx_seq.wrapping_add(1);
    Ok((st.sfx_seq as i64, 0.0, String::new()))
}

fn h_tex_bind(args: &[Arg]) -> Result<(i64, f64, String), i32> {
    // tex_bind(tex_id, media_handle, seg_index)
    if args.len() < 3 {
        return Err(-1);
    }
    let tex_id = args[0].as_i64();
    let media = args[1].as_i64() as u64;
    let seg = args[2].as_i64() as u32;
    if media == 0 {
        return Err(-3);
    }
    let mut st = lock_state();
    st.tex_bindings.insert(tex_id, (media, seg));
    Ok((0, 0.0, String::new()))
}

fn h_physics_overlap(args: &[Arg]) -> Result<(i64, f64, String), i32> {
    // 两个 AABB：ax,ay,az,bx,by,bz 为各自 min/max 共 12 个 f64。
    if args.len() < 12 {
        return Err(-1);
    }
    let a = [
        args[0].as_f64() as f32,
        args[1].as_f64() as f32,
        args[2].as_f64() as f32,
        args[3].as_f64() as f32,
        args[4].as_f64() as f32,
        args[5].as_f64() as f32,
    ];
    let b = [
        args[6].as_f64() as f32,
        args[7].as_f64() as f32,
        args[8].as_f64() as f32,
        args[9].as_f64() as f32,
        args[10].as_f64() as f32,
        args[11].as_f64() as f32,
    ];
    let overlap = aabb_overlap(&a, &b);
    Ok((if overlap { 1 } else { 0 }, 0.0, String::new()))
}

// ───────────────────────── C ABI ─────────────────────────

fn read_cstr(ptr: *const u8, len: usize) -> String {
    if ptr.is_null() || len == 0 {
        return String::new();
    }
    let bytes = unsafe { std::slice::from_raw_parts(ptr, len) };
    String::from_utf8_lossy(bytes).into_owned()
}

fn write_name(out: *mut u8, cap: usize, s: &str) -> i32 {
    let bytes = s.as_bytes();
    if out.is_null() || cap <= bytes.len() {
        return bytes.len() as i32;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), out, bytes.len());
        *out.add(bytes.len()) = 0;
    }
    bytes.len() as i32
}

#[no_mangle]
pub extern "C" fn sf_private_stmt_count() -> u32 {
    registry().len() as u32
}

/// 取第 idx 条语句名。返回不含 NUL 长度；缓冲不足返回所需长度。
#[no_mangle]
pub extern "C" fn sf_private_stmt_name(idx: u32, out: *mut u8, cap: usize) -> i32 {
    let Some((name, _)) = registry().get(idx as usize) else {
        return -1;
    };
    write_name(out, cap, name)
}

/// 调用私有语句。
/// - name/name_len：语句名（UTF-8，不要求 NUL）
/// - args/argc：[`SfValue`] 数组
/// - out：可空；非空时写入 [`SfResultC`]，其中字符串指针仅本次调用有效
/// 返回 0 成功，负数为错误码（-1 参数错误 / -2 节点不存在 / -3 媒体句柄无效等）。
#[no_mangle]
pub extern "C" fn sf_private_stmt_invoke(
    name: *const u8,
    name_len: usize,
    args: *const SfValue,
    argc: u32,
    out: *mut SfResultC,
) -> i32 {
    let name = read_cstr(name, name_len);
    let handler = match registry().iter().find(|(n, _)| n == &name) {
        Some((_, h)) => *h,
        None => {
            if !out.is_null() {
                unsafe { *out = SfResultC::err(-4) };
            }
            return -4;
        }
    };

    let mut owned: Vec<Arg> = Vec::with_capacity(argc as usize);
    if !args.is_null() && argc > 0 {
        let slice = unsafe { std::slice::from_raw_parts(args, argc as usize) };
        for v in slice {
            let a = match v.kind {
                1 => Arg::Int(v.i),
                2 => Arg::Real(v.f),
                3 => Arg::Str(read_cstr(v.s, v.slen)),
                _ => Arg::Null,
            };
            owned.push(a);
        }
    }

    let result = handler(&owned);

    // 字符串结果放进全局槽，保证指针在下次 invoke 前有效。
    static LAST_STR: OnceLock<Mutex<String>> = OnceLock::new();
    let slot = LAST_STR.get_or_init(|| Mutex::new(String::new()));
    let mut slot_guard = slot.lock().unwrap_or_else(|e| e.into_inner());

    let (code, i, f, s) = match result {
        Ok((i, f, s)) => (0, i, f, s),
        Err(c) => (c, 0, 0.0, String::new()),
    };
    *slot_guard = s;

    if !out.is_null() {
        let c = SfResultC {
            code,
            i,
            f,
            s: if slot_guard.is_empty() {
                std::ptr::null()
            } else {
                slot_guard.as_ptr()
            },
            slen: slot_guard.len(),
        };
        unsafe { *out = c };
    }
    code
}
