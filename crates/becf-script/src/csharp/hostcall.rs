//! C# → Rust 宿主反向调用：**文件信箱**同步桥（Experimental）。
//!
//! ## 为什么是文件而不是 P/Invoke 委托
//! `becf-script` 是 rlib，单独跑 `cargo test -p becf-script` 时进程里没有
//! 导出 `becf_cs_host_call` 的 cdylib；C# 侧 `[DllImport]` 会在首次调用时抛
//! `DllNotFoundException`。文件信箱复用现有 result/error 文件式通道，C#5 + 旧
//! csc 下最稳，且不需要跨 ABI 传指针。引擎正式包（mainstream.dll 导出
//! `becf_cs_host_call`）另有 `bridge.rs` 的 P/Invoke 快路径；两条通道并存，
//! 本模块是**不依赖 cdylib 的可测试兜底**。
//!
//! ## 线格式（单行，字段用 `\t` 分隔，转义与 `compiler::escape_field` 一致）
//! * 请求：`name \t arg`（`arg` 为空表示无参；多参数用 JSON 数组，如 `[1,2,3]`）。
//! * 响应：`N` / `B1` / `B0` / `F<invariant 数字>` / `S<转义字符串>`；
//!   宿主侧错误（含未知名、参数解析失败、panic）统一为 `E<转义消息>`，
//!   由 C# `BecfHost.Call` 原样带回脚本，**绝不 panic 穿过 FFI/线程边界**。
//!
//! ## 生命周期
//! 每次 `Dispatch` 由 [`super::hosting`] 起一个服务线程轮询请求文件，
//! `Dispatch` 返回前必须 stop + join（见 `dispatch_in_dll_with_host`），
//! 不留后台线程。本模块的 [`serve_once`] 只处理“当前已存在的一条请求”，
//! 不负责线程启停。

use std::path::{Path, PathBuf};

use crate::vm::{Host, Value};

use super::compiler::escape_field;

/// 请求文件名（相对进程当前工作目录；与 C# `BecfHost` 一致）。
pub const REQ_FILE: &str = "becf_host_req.txt";
/// 响应文件名（相对进程当前工作目录）。
pub const RESP_FILE: &str = "becf_host_resp.txt";

/// 信箱请求/响应的轮询间隔（毫秒）。
pub const POLL_INTERVAL_MS: u64 = 5;

/// 文件信箱桥当前允许的宿主函数白名单（Experimental 最小面）。
///
/// 这些名字与 BECF 脚本 / 引擎 `EntityHost` 上的同名函数一致；不在表内的名字
/// 返回 `E...`，而不是静默当成无参调用。需要扩展时在这里登记并补集成测试。
pub const SUPPORTED_NAMES: &[&str] = &[
    "log",
    "self_pos",
    "set_pos",
    "self_yaw",
    "set_yaw",
    "self_name",
    "entity_id",
    "world_transform",
    "local_transform",
    "is_key_down",
    // 2D 精灵（契约第 5 节，共 14 个；entity 可省略，参数校验见 dispatch）。
    "sprite_set_texture",
    "sprite_set_atlas",
    "sprite_set_region",
    "sprite_set_frame",
    "sprite_frame",
    "sprite_direction",
    "sprite_play",
    "sprite_pause",
    "sprite_resume",
    "sprite_stop",
    "sprite_is_playing",
    "sprite_animation_frame",
    "sprite_sorting",
    "sprite_flip",
];

/// 工作目录下的请求文件路径。
pub fn req_path_in(cwd: &Path) -> PathBuf {
    cwd.join(REQ_FILE)
}

/// 工作目录下的响应文件路径。
pub fn resp_path_in(cwd: &Path) -> PathBuf {
    cwd.join(RESP_FILE)
}

/// 处理一次信箱请求。
///
/// * 请求文件不存在：返回 `Ok(false)`（本轮无请求）。
/// * 请求存在：读取、派发、原子写响应、删除请求，返回 `Ok(true)`。
/// * 读文件等瞬时 IO 错误：返回 `Err(String)`，由服务线程稍后重试；
///   解析/派发/宿主 panic 等“请求级”错误不返回 Err，而是写 `E<msg>` 响应，
///   保证 C# 侧一定能拿到一行结果。
pub fn serve_once(
    req: &Path,
    resp: &Path,
    host: &mut dyn Host,
) -> Result<bool, String> {
    if !req.exists() {
        return Ok(false);
    }

    let bytes = match std::fs::read(req) {
        Ok(b) => b,
        Err(e) => return Err(format!("读取宿主请求文件 {} 失败: {e}", req.display())),
    };
    let text = String::from_utf8_lossy(&bytes);
    let first = text.lines().next().unwrap_or("");

    // 只按第一个 tab 切分：arg 内部允许出现转义后的 `\t`（字面两字符），
    // 真实 tab 已被 escape_field 转义，因此原始行里不会有第二个未转义 tab。
    let (name_esc, arg_esc) = match first.find('\t') {
        Some(i) => (&first[..i], &first[i + 1..]),
        None => (first, ""),
    };
    let name = unescape_field(name_esc);
    let arg = unescape_field(arg_esc);

    let response = dispatch(&name, &arg, host);

    // 原子写：先写同目录 tmp 再 rename，避免 C# 轮询时读到半行。
    let tmp = resp.with_file_name(format!(
        "{}.tmp",
        resp.file_name().and_then(|s| s.to_str()).unwrap_or("becf_host_resp.txt")
    ));
    let _ = std::fs::remove_file(resp);
    std::fs::write(&tmp, response.as_bytes())
        .map_err(|e| format!("写宿主响应临时文件 {} 失败: {e}", tmp.display()))?;
    std::fs::rename(&tmp, resp).map_err(|e| {
        format!(
            "重命名宿主响应 {} -> {} 失败: {e}",
            tmp.display(),
            resp.display()
        )
    })?;

    // 请求处理完再删；删除失败不影响本次响应（下一轮可能重放同一请求，
    // C# 侧会先清旧响应，重复写同值响应是幂等的）。
    let _ = std::fs::remove_file(req);
    Ok(true)
}

/// 把一个请求派发给 [`Host`]，返回响应行（不含换行）。
fn dispatch(name: &str, arg: &str, host: &mut dyn Host) -> String {
    if !SUPPORTED_NAMES.contains(&name) {
        return error_line(&format!(
            "C# host mailbox: unsupported host function '{name}' \
             (Experimental allowlist: {})",
            SUPPORTED_NAMES.join(", ")
        ));
    }

    let args = match parse_args(arg) {
        Ok(a) => a,
        Err(e) => return error_line(&e),
    };

    // sprite_* 缺参时在信箱边界直接回可读 E，不把越界下标带进引擎 Host::call。
    // 口径与 Lua/Python Entity 分派共用 component_api::sprite_required_args：
    // 表中是“省略 entity”的必填数；显式传 entity 时实参总数多 1。
    if let Some((min, required)) = crate::component_api::sprite_required_args(name) {
        if args.len() < min {
            return error_line(&format!(
                "{name} 参数不足：省略 entity 时至少需要 {min} 个参数（{required}），\
                 显式传 entity 时再多 1 个；实际收到 {} 个",
                args.len()
            ));
        }
    }

    // 宿主实现可能 panic（引擎侧 bug）。在信箱边界 catch_unwind，转成 E 响应，
    // 绝不让 panic 穿过服务线程 / CLR 边界导致 C# 侧无限等待。
    let result = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        host.call(name, &args)
    })) {
        Ok(v) => v,
        Err(_) => {
            return error_line(&format!(
                "host function '{name}' panicked; caught at C# mailbox boundary"
            ))
        }
    };

    encode_value(&result)
}

/// 请求 arg → Host 参数列表。
///
/// * 空串：无参。
/// * 以 `[` 开头：按 JSON 数组解析（`set_pos` 等多参函数用 `[1,2,3]`）；
///   解析失败或不是数组都返回明确错误（E 响应），不静默当字符串。
/// * 其它：整体作为一个字符串参数（`log("hi")`、`is_key_down("W")`）。
fn parse_args(arg: &str) -> Result<Vec<Value>, String> {
    let trimmed = arg.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    if trimmed.starts_with('[') {
        let json = becf_json::parse(trimmed)
            .map_err(|e| format!("宿主参数 JSON 数组解析失败: {e}"))?;
        let arr = json
            .as_arr()
            .ok_or_else(|| "宿主参数必须是 JSON 数组（如 [1,2,3]）".to_string())?;
        return Ok(arr.iter().map(json_to_value).collect());
    }
    Ok(vec![Value::Str(arg.to_string())])
}

/// JSON 标量/数组/对象 → [`Value`]（与 `csharp/bridge.rs` 的口径一致）。
fn json_to_value(j: &becf_json::Json) -> Value {
    use becf_json::Json;
    match j {
        Json::Null => Value::Nil,
        Json::Bool(b) => Value::Bool(*b),
        Json::Num(n) => Value::Num(*n),
        Json::Str(s) => Value::Str(s.clone()),
        Json::Arr(items) => {
            let v: Vec<Value> = items.iter().map(json_to_value).collect();
            Value::Arr(std::rc::Rc::new(std::cell::RefCell::new(v)))
        }
        Json::Obj(pairs) => {
            let mut out = std::collections::HashMap::new();
            for (k, val) in pairs {
                out.insert(k.clone(), json_to_value(val));
            }
            Value::Map(std::rc::Rc::new(std::cell::RefCell::new(out)))
        }
    }
}

/// Host 返回值 → 响应行。
///
/// 标量直接用与 `decode_result` 一致的标签；数组/字典序列化为 JSON 字符串
/// 放进 `S`（C# 侧拿到的是 JSON 文本）；函数等不可跨边界类型按 `N` 处理。
pub fn encode_value(v: &Value) -> String {
    match v {
        Value::Nil => "N".to_string(),
        Value::Bool(b) => if *b { "B1" } else { "B0" }.to_string(),
        Value::Num(n) => {
            if n.is_finite() {
                format!("F{}", format_f64(*n))
            } else {
                // NaN/Inf 无法用 invariant 数字表示，按 nil 处理，不输出非法 F。
                "N".to_string()
            }
        }
        Value::Str(s) => format!("S{}", escape_field(s)),
        Value::Arr(_) | Value::Map(_) => {
            format!("S{}", escape_field(&value_to_json(v)))
        }
        Value::Func(_) | Value::HostFn(_) | Value::Builtin(_) => "N".to_string(),
    }
}

/// f64 的稳定文本：整数不带 `.0`（与引擎 `Value::as_str` 口径一致），
/// 其余走 Rust 最短往返 Display（小数点/指数均为 invariant 形态）。
fn format_f64(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e16 {
        format!("{}", n as i64)
    } else {
        format!("{n}")
    }
}

/// 数组/字典的最小 JSON 序列化（字符串做 JSON 转义）。
fn value_to_json(v: &Value) -> String {
    match v {
        Value::Nil => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Num(n) => {
            if n.is_finite() {
                format_f64(*n)
            } else {
                "null".to_string()
            }
        }
        Value::Str(s) => format!("\"{}\"", escape_json(s)),
        Value::Arr(items) => {
            let inner: Vec<String> = items
                .borrow()
                .iter()
                .map(value_to_json)
                .collect();
            format!("[{}]", inner.join(","))
        }
        Value::Map(map) => {
            let inner: Vec<String> = map
                .borrow()
                .iter()
                .map(|(k, val)| {
                    format!("\"{}\":{}", escape_json(k), value_to_json(val))
                })
                .collect();
            format!("{{{}}}", inner.join(","))
        }
        Value::Func(_) | Value::HostFn(_) | Value::Builtin(_) => "null".to_string(),
    }
}

fn escape_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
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
    out
}

/// 错误响应行：`E<转义消息>`。
fn error_line(message: &str) -> String {
    format!("E{}", escape_field(message))
}

/// 反转义请求字段（与 C# `Bridge.Unescape` / `mod::unescape_field` 对应）。
fn unescape_field(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('t') => out.push('\t'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    /// 记录调用、按名字返回固定值的测试宿主。
    struct FakeHost {
        calls: Vec<(String, Vec<Value>)>,
    }

    impl FakeHost {
        fn new() -> Self {
            FakeHost { calls: Vec::new() }
        }
    }

    impl Host for FakeHost {
        fn call(&mut self, name: &str, args: &[Value]) -> Value {
            self.calls.push((name.to_string(), args.to_vec()));
            match name {
                "log" => Value::Num(1.0),
                "self_pos" => Value::Arr(Rc::new(RefCell::new(vec![
                    Value::Num(1.0),
                    Value::Num(2.0),
                    Value::Num(3.0),
                ]))),
                "self_name" => Value::Str("Player".to_string()),
                "is_key_down" => Value::Bool(true),
                _ => Value::Nil,
            }
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "becf_hostcall_{}_{}_{}",
            std::process::id(),
            tag,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn no_request_returns_false() {
        let dir = temp_dir("none");
        let req = dir.join(REQ_FILE);
        let resp = dir.join(RESP_FILE);
        let mut host = FakeHost::new();
        assert!(!serve_once(&req, &resp, &mut host).unwrap());
        assert!(!resp.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn log_and_self_pos_responses_are_correct() {
        let dir = temp_dir("ok");
        let req = dir.join(REQ_FILE);
        let resp = dir.join(RESP_FILE);
        let mut host = FakeHost::new();

        // log：参数为普通字符串，返回 F1（引擎 log 实际返回 1）。
        std::fs::write(&req, "log\thi").unwrap();
        assert!(serve_once(&req, &resp, &mut host).unwrap());
        assert_eq!(std::fs::read_to_string(&resp).unwrap(), "F1");
        assert!(!req.exists(), "处理完应删除请求文件");
        assert_eq!(host.calls[0].0, "log");
        assert!(matches!(&host.calls[0].1[0], Value::Str(s) if s == "hi"));

        // self_pos：无参，Arr 编码为 S<JSON>。
        std::fs::write(&req, "self_pos\t").unwrap();
        assert!(serve_once(&req, &resp, &mut host).unwrap());
        assert_eq!(std::fs::read_to_string(&resp).unwrap(), "S[1,2,3]");
        assert_eq!(host.calls[1].0, "self_pos");
        assert!(host.calls[1].1.is_empty());

        // self_name 字符串转义往返。
        std::fs::write(&req, "self_name\t").unwrap();
        assert!(serve_once(&req, &resp, &mut host).unwrap());
        assert_eq!(std::fs::read_to_string(&resp).unwrap(), "SPlayer");

        // is_key_down 布尔。
        std::fs::write(&req, "is_key_down\tW").unwrap();
        assert!(serve_once(&req, &resp, &mut host).unwrap());
        assert_eq!(std::fs::read_to_string(&resp).unwrap(), "B1");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn escaped_arg_is_unescaped_before_dispatch() {
        let dir = temp_dir("esc");
        let req = dir.join(REQ_FILE);
        let resp = dir.join(RESP_FILE);
        let mut host = FakeHost::new();

        // 写入的是转义后的请求行：log \t a<TAB>b\nc\\d
        std::fs::write(&req, "log\ta\\tb\\nc\\\\d").unwrap();
        serve_once(&req, &resp, &mut host).unwrap();
        match &host.calls[0].1[0] {
            Value::Str(s) => assert_eq!(s, "a\tb\nc\\d"),
            other => panic!("{other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn multi_arg_json_array_is_split() {
        let dir = temp_dir("args");
        let req = dir.join(REQ_FILE);
        let resp = dir.join(RESP_FILE);
        let mut host = FakeHost::new();

        std::fs::write(&req, "set_pos\t[1,2.5,3]").unwrap();
        serve_once(&req, &resp, &mut host).unwrap();
        assert_eq!(host.calls[0].0, "set_pos");
        assert_eq!(host.calls[0].1.len(), 3);
        assert!(matches!(host.calls[0].1[1], Value::Num(n) if (n - 2.5).abs() < 1e-9));

        // 非法 JSON 数组 → E 响应，不 panic。
        std::fs::write(&req, "set_pos\t[1,2,").unwrap();
        serve_once(&req, &resp, &mut host).unwrap();
        let out = std::fs::read_to_string(&resp).unwrap();
        assert!(out.starts_with('E'), "非法参数应回 E：{out}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unknown_name_returns_error_line_not_panic() {
        let dir = temp_dir("unknown");
        let req = dir.join(REQ_FILE);
        let resp = dir.join(RESP_FILE);
        let mut host = FakeHost::new();

        std::fs::write(&req, "totally_missing\t").unwrap();
        assert!(serve_once(&req, &resp, &mut host).unwrap());
        let out = std::fs::read_to_string(&resp).unwrap();
        assert!(out.starts_with("E"), "未知名必须回 E：{out}");
        assert!(out.contains("totally_missing"), "错误应带函数名：{out}");
        assert!(host.calls.is_empty(), "未知名不应调用 Host");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn all_contract_sprite_names_are_whitelisted() {
        for name in [
            "sprite_set_texture",
            "sprite_set_atlas",
            "sprite_set_region",
            "sprite_set_frame",
            "sprite_frame",
            "sprite_direction",
            "sprite_play",
            "sprite_pause",
            "sprite_resume",
            "sprite_stop",
            "sprite_is_playing",
            "sprite_animation_frame",
            "sprite_sorting",
            "sprite_flip",
        ] {
            assert!(SUPPORTED_NAMES.contains(&name), "白名单缺少 {name}");
        }
    }

    #[test]
    fn sprite_missing_args_are_readable_errors_and_valid_args_forward() {
        let dir = temp_dir("sprite");
        let req = dir.join(REQ_FILE);
        let resp = dir.join(RESP_FILE);
        let mut host = FakeHost::new();

        // 缺必填参数（set_atlas 省略 entity 时至少 4 个）→ E 响应，且不调用 Host。
        std::fs::write(&req, "sprite_set_atlas\t[1,2]").unwrap();
        assert!(serve_once(&req, &resp, &mut host).unwrap());
        let out = std::fs::read_to_string(&resp).unwrap();
        assert!(out.starts_with('E'), "缺参应回 E：{out}");
        assert!(out.contains("sprite_set_atlas"), "{out}");
        assert!(out.contains("cell_w"), "{out}");
        assert!(host.calls.is_empty(), "缺参不应调用 Host");

        // 参数齐全（省略 entity 的 4 个值）→ 放行到 Host（FakeHost 兜底 N）。
        std::fs::write(&req, "sprite_set_atlas\t[32,48,10,4]").unwrap();
        assert!(serve_once(&req, &resp, &mut host).unwrap());
        let out = std::fs::read_to_string(&resp).unwrap();
        assert_eq!(out, "N");
        assert_eq!(host.calls[0].0, "sprite_set_atlas");
        assert_eq!(host.calls[0].1.len(), 4);

        // 无参 sprite_pause（entity 可省）也放行，不越界。
        std::fs::write(&req, "sprite_pause\t").unwrap();
        assert!(serve_once(&req, &resp, &mut host).unwrap());
        assert_eq!(host.calls[1].0, "sprite_pause");
        assert!(host.calls[1].1.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn host_panic_is_caught_as_error_line() {
        struct PanicHost;
        impl Host for PanicHost {
            fn call(&mut self, _name: &str, _args: &[Value]) -> Value {
                panic!("boom-in-host");
            }
        }
        let dir = temp_dir("panic");
        let req = dir.join(REQ_FILE);
        let resp = dir.join(RESP_FILE);
        let mut host = PanicHost;
        std::fs::write(&req, "log\thi").unwrap();
        assert!(serve_once(&req, &resp, &mut host).unwrap());
        let out = std::fs::read_to_string(&resp).unwrap();
        assert!(out.starts_with('E'), "panic 必须转 E：{out}");
        assert!(out.contains("panicked"), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn encode_value_tags_match_decode_result() {
        assert_eq!(encode_value(&Value::Nil), "N");
        assert_eq!(encode_value(&Value::Bool(true)), "B1");
        assert_eq!(encode_value(&Value::Bool(false)), "B0");
        assert_eq!(encode_value(&Value::Num(42.0)), "F42");
        assert_eq!(encode_value(&Value::Num(2.5)), "F2.5");
        assert_eq!(encode_value(&Value::Str("a\tb".into())), "Sa\\tb");
    }
}
