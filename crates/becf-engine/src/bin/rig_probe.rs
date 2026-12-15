//! 无头骨骼/动画验收探针可执行文件。
//!
//! 用法：`rig-probe [--rig-probe] <file.bf> <clip|--list> [t...] [--out DIR]`
//! 逻辑全部在 `becf_engine::rig_probe_cli`，本文件只做参数转发与退出码。

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = becf_engine::rig_probe_cli::run_args(&args);
    std::process::exit(code);
}
