//! 内嵌 BECF 脚本库（`BECFLIBS` 容器）与 C ABI。
//!
//! 打包产物由 `bfpack --libs ... -o libs.bin` 生成，构建时通过
//! `include_bytes!` 嵌入 Secondaryflow.dll；运行期不依赖外部 `.becflib`。
//! 公开引擎仓库只带空容器；游戏专用库由私有项目提供，不进入引擎。

use std::ffi::{CStr, CString};
use std::os::raw::c_char;
use std::ptr;
use std::sync::OnceLock;

const PACK_MAGIC: &[u8; 8] = b"BECFLIBS";
const LIB_MAGIC: &[u8; 8] = b"BECFLIB1";
const LIB_ABI: u32 = 1;

#[repr(C)]
pub struct SfLibSymbolC {
    pub name: *const c_char,
    pub kind: u32,
    pub line: u32,
    pub col: u32,
    pub index: u32,
    pub source_file: *const c_char,
}

struct ParsedSymbol {
    c: SfLibSymbolC,
    _name: CString,
    _source: CString,
}

struct LibEntry {
    name: CString,
    bytes: &'static [u8],
    symbols: Vec<ParsedSymbol>,
}

// 原始 C 指针只指向静态内嵌字节和不可变 CString 堆缓冲；初始化后不再修改。
unsafe impl Send for LibEntry {}
unsafe impl Sync for LibEntry {}

static LIBS_BIN: &[u8] = include_bytes!("../libs/libs.bin");
static ENTRIES: OnceLock<Vec<LibEntry>> = OnceLock::new();

fn read_u32(b: &[u8], at: &mut usize) -> Option<u32> {
    if *at + 4 > b.len() {
        return None;
    }
    let v = u32::from_le_bytes([b[*at], b[*at + 1], b[*at + 2], b[*at + 3]]);
    *at += 4;
    Some(v)
}

fn read_str(b: &[u8], at: &mut usize) -> Option<String> {
    let n = read_u32(b, at)? as usize;
    if *at + n > b.len() {
        return None;
    }
    let s = std::str::from_utf8(&b[*at..*at + n]).ok()?.to_string();
    *at += n;
    Some(s)
}

fn parse_lib_symbols(bytes: &'static [u8]) -> Vec<ParsedSymbol> {
    let mut at = 8;
    if bytes.len() < 8 + 4 || &bytes[..8] != LIB_MAGIC {
        return Vec::new();
    }
    let Some(abi) = read_u32(bytes, &mut at) else { return Vec::new() };
    if abi != LIB_ABI {
        return Vec::new();
    }
    let Some(_name) = read_str(bytes, &mut at) else { return Vec::new() };
    let Some(_version) = read_str(bytes, &mut at) else { return Vec::new() };
    if at + 32 > bytes.len() {
        return Vec::new();
    }
    at += 32;
    let Some(_flags) = read_u32(bytes, &mut at) else { return Vec::new() };

    let Some(import_count) = read_u32(bytes, &mut at) else { return Vec::new() };
    for _ in 0..import_count {
        if read_str(bytes, &mut at).is_none() {
            return Vec::new();
        }
    }

    let Some(symbol_count) = read_u32(bytes, &mut at) else { return Vec::new() };
    let mut out = Vec::with_capacity(symbol_count as usize);
    for _ in 0..symbol_count {
        let Some(kind_byte) = bytes.get(at).copied() else { break };
        at += 1;
        let kind = match kind_byte {
            1 => 1,
            2 => 2,
            _ => break,
        };
        let Some(name) = read_str(bytes, &mut at) else { break };
        let Some(source) = read_str(bytes, &mut at) else { break };
        let Some(line) = read_u32(bytes, &mut at) else { break };
        let Some(col) = read_u32(bytes, &mut at) else { break };
        let Some(index) = read_u32(bytes, &mut at) else { break };

        let c_name = CString::new(name).unwrap_or_default();
        let c_source = CString::new(source).unwrap_or_default();
        let c = SfLibSymbolC {
            name: c_name.as_ptr(),
            kind,
            line,
            col,
            index,
            source_file: c_source.as_ptr(),
        };
        out.push(ParsedSymbol {
            c,
            _name: c_name,
            _source: c_source,
        });
    }
    out
}

fn entries() -> &'static Vec<LibEntry> {
    ENTRIES.get_or_init(|| {
        let mut out = Vec::new();
        if LIBS_BIN.len() < 12 || &LIBS_BIN[..8] != PACK_MAGIC {
            return out;
        }
        let mut at = 8;
        let Some(abi) = read_u32(LIBS_BIN, &mut at) else { return out };
        if abi != LIB_ABI {
            return out;
        }
        let Some(count) = read_u32(LIBS_BIN, &mut at) else { return out };
        for _ in 0..count {
            let Some(name) = read_str(LIBS_BIN, &mut at) else { break };
            let Some(len) = read_u32(LIBS_BIN, &mut at) else { break };
            let len = len as usize;
            if at + len > LIBS_BIN.len() {
                break;
            }
            let bytes = &LIBS_BIN[at..at + len];
            at += len;
            let c_name = CString::new(name).unwrap_or_default();
            let symbols = parse_lib_symbols(bytes);
            out.push(LibEntry {
                name: c_name,
                bytes,
                symbols,
            });
        }
        out
    })
}

fn find_by_name(name: &str) -> Option<&'static LibEntry> {
    entries().iter().find(|e| e.name.to_str().ok() == Some(name))
}

fn find_by_ptr(lib: *const c_char) -> Option<&'static LibEntry> {
    if lib.is_null() {
        return None;
    }
    let p = lib as usize;
    let base = LIBS_BIN.as_ptr() as usize;
    let end = base + LIBS_BIN.len();
    if p < base || p >= end {
        return None;
    }
    entries().iter().find(|e| {
        let s = e.bytes.as_ptr() as usize;
        let e_end = s + e.bytes.len();
        p >= s && p < e_end
    })
}

/// 返回内嵌库数量。
#[no_mangle]
pub extern "C" fn sf_lib_count() -> u32 {
    entries().len() as u32
}

/// 复制第 i 个库名到调用方缓冲区；返回不含 NUL 的长度，错误返回负数。
#[no_mangle]
pub extern "C" fn sf_lib_name(i: u32, out: *mut u8, cap: usize) -> i32 {
    let Some(entry) = entries().get(i as usize) else {
        return -1;
    };
    if out.is_null() || cap == 0 {
        return -2;
    }
    let bytes = entry.name.as_bytes();
    if bytes.len() + 1 > cap {
        return -3;
    }
    unsafe {
        ptr::copy_nonoverlapping(bytes.as_ptr(), out, bytes.len());
        *out.add(bytes.len()) = 0;
    }
    bytes.len() as i32
}

/// 按名字打开库，返回静态 BECFLIB1 字节指针；`len` 输出字节长度。
#[no_mangle]
pub extern "C" fn sf_lib_open(name: *const c_char, len: *mut u32) -> *const u8 {
    if name.is_null() {
        return ptr::null();
    }
    let Ok(cname) = unsafe { CStr::from_ptr(name) }.to_str() else {
        return ptr::null();
    };
    let Some(entry) = find_by_name(cname) else {
        return ptr::null();
    };
    if !len.is_null() {
        unsafe { *len = entry.bytes.len() as u32 };
    }
    entry.bytes.as_ptr()
}

/// 按库名或 `sf_lib_open` 返回的库指针查询导出符号。
/// 成功返回静态 `SfLibSymbolC` 指针；未找到返回 null。
#[no_mangle]
pub extern "C" fn sf_lib_symbol(
    lib: *const c_char,
    sym: *const c_char,
) -> *const SfLibSymbolC {
    if sym.is_null() {
        return ptr::null();
    }
    let Some(entry) = find_by_ptr(lib).or_else(|| {
        if lib.is_null() {
            None
        } else {
            let Ok(name) = unsafe { CStr::from_ptr(lib) }.to_str() else {
                return None;
            };
            find_by_name(name)
        }
    }) else {
        return ptr::null();
    };
    let Ok(sym_name) = unsafe { CStr::from_ptr(sym) }.to_str() else {
        return ptr::null();
    };
    entry
        .symbols
        .iter()
        .find(|s| unsafe {
            !s.c.name.is_null()
                && CStr::from_ptr(s.c.name).to_str().ok() == Some(sym_name)
        })
        .map(|s| &s.c as *const SfLibSymbolC)
        .unwrap_or(ptr::null())
}

/// 内嵌库容器 ABI（与 becf-script::library::LIB_ABI 一致）。
#[no_mangle]
pub extern "C" fn sf_lib_abi() -> u32 {
    LIB_ABI
}

/// 可选：按名字返回库字节长度。
#[no_mangle]
pub extern "C" fn sf_lib_size(name: *const c_char) -> u32 {
    if name.is_null() {
        return 0;
    }
    let Ok(cname) = unsafe { CStr::from_ptr(name) }.to_str() else {
        return 0;
    };
    find_by_name(cname).map(|e| e.bytes.len() as u32).unwrap_or(0)
}
