//! GAP-3 回归（2026-12-09，裁定方案 c：trait 默认方法 + 零波及）。
//!
//! 经 `BackendRegistry::compile_named_for("becf", src, 真实路径)` 编译并运行到
//! 内嵌调用错误时，双坐标的 BECF 文件段必须是真实文件名；旧入口
//! `compile_for`（默认转发 `compile`）保持 `<unnamed>` 行为不变。
//!
//! 另覆盖 Lua 后端：`compile_named_for("lua", .., path)` 把真实路径作为
//! Lua chunk 名，运行期错误回溯携带该文件名。
//!
//! 运行（Python 侧测试需串行；本文件虽只用 Lua，仍按要求串行）：
//! `cargo test -p becf-script --test f_embed_filename -- --test-threads=1`

use becf_script::backend::{BackendError, BackendRegistry};
use becf_script::{Host, Value};

struct NilHost;

impl Host for NilHost {
    fn call(&mut self, _name: &str, _args: &[Value]) -> Value {
        Value::Nil
    }
}

/// 第 2 行是 `lua(...)` 调用；Lua 侧 `error('boom')` 必然产生运行期错误。
const BECF_SRC: &str = "on tick() {\n    lua(\"error('boom')\")\n}\n";

fn becf_event_error(named: bool) -> String {
    let reg = BackendRegistry::new();
    let mut script = if named {
        reg.compile_named_for("becf", BECF_SRC, "room_elaina_home.becf")
            .expect("compile_named_for 编译应成功")
    } else {
        reg.compile_for("becf", BECF_SRC)
            .expect("compile_for 编译应成功")
    };
    let mut host = NilHost;
    let err = script
        .call_event("tick", &[], &mut host)
        .expect_err("lua error 应使事件调用返回 Err");
    match err {
        BackendError::Runtime(msg) => msg,
        other => panic!("期望 BackendError::Runtime，实际：{other:?}"),
    }
}

#[test]
fn named_becf_compile_shows_real_file_in_dual_coordinate() {
    let msg = becf_event_error(true);
    assert!(
        msg.contains("room_elaina_home.becf:2"),
        "双坐标前半截应为真实文件:行（期望 room_elaina_home.becf:2），实际：{msg}"
    );
    assert!(
        msg.contains("← lua:"),
        "应保留内嵌语言第二坐标（← lua:行），实际：{msg}"
    );
    assert!(
        !msg.contains("<unnamed>"),
        "传入真实文件名后不应再出现 <unnamed>，实际：{msg}"
    );
}

#[test]
fn legacy_compile_for_keeps_unnamed_coordinate() {
    let msg = becf_event_error(false);
    assert!(
        msg.contains("<unnamed>"),
        "旧 compile_for 入口应保持 <unnamed>，实际：{msg}"
    );
    assert!(
        !msg.contains("room_elaina_home.becf"),
        "旧入口不应携带真实文件名，实际：{msg}"
    );
}

#[test]
fn named_lua_compile_uses_real_chunk_name() {
    let reg = BackendRegistry::new();
    let src = "function on_tick() error('boom-lua') end\n";
    let mut script = reg
        .compile_named_for("lua", src, "room_elaina_home.lua")
        .expect("Lua compile_named 应成功");
    let mut host = NilHost;
    let err = script
        .call_event("tick", &[], &mut host)
        .expect_err("Lua error 应使事件调用返回 Err");
    let msg = match err {
        BackendError::Runtime(m) => m,
        other => panic!("期望 BackendError::Runtime，实际：{other:?}"),
    };
    assert!(
        msg.contains("room_elaina_home.lua"),
        "Lua 运行期错误应携带真实 chunk 名 room_elaina_home.lua，实际：{msg}"
    );
}
