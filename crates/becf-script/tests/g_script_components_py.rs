//! G 线组件反射 · Python 路径（`docs/port/脚本组件引用-三语言-20261213.md`）。
//!
//! 验证 Python 脚本通过 prelude 注入的 `Entity` / `Physics` / `AudioListener`
//! 运行期引用/创建任意组件，语义与 BECF/Lua 完全一致（共用
//! `component_api::dispatch` / `audio_api::dispatch_audio`）：
//!
//! * add/get/set/remove、简写 component_get/set/field；
//! * 唯一组件重复 add 返回同一下标；未知 kind 抛 RuntimeError 且无副作用；
//! * Physics.gravity property 实时读写（不缓存）；跳跃改 velocity.y；
//! * AudioSource Unity 字段全量往返（loop/min_distance 归一）、声部状态流转、
//!   缺 clip 丢弃计数、one_shot 不占槽、AudioListener.volume 钳制读写；
//! * `include_str!` 载入 projects/script_comp/scripts/jump.py / audio.py 跑事件。
//!
//! 宿主用 `support/contract_host.rs`（引擎 runtime_api 契约的测试替身）。
//!
//! CPython 是进程内全局状态：所有用例一把全局锁串行（`--test-threads=1`
//! 亦可），并带 10s 外层硬守护，防止解释器/超时线程挂住 cargo。
//!
//! 运行：`cargo test -p becf-script --test g_script_components_py -- --test-threads=1`

#[path = "support/contract_host.rs"]
mod contract_host;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use becf_script::backend::BackendError;
use becf_script::pyhost::script::PyScript;
use becf_script::pyhost;
use becf_script::{CompiledScript, Value};
use contract_host::ContractHost;

static PY_LOCK: Mutex<()> = Mutex::new(());

struct TestGuard {
    _m: std::sync::MutexGuard<'static, ()>,
    cancel: Arc<AtomicBool>,
}

impl Drop for TestGuard {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::SeqCst);
    }
}

/// 串行化 + 10s 硬守护（与 f_embed_python.rs 同口径）。
fn lock() -> TestGuard {
    let m = PY_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let cancel = Arc::new(AtomicBool::new(false));
    let c = cancel.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(10));
        if !c.load(Ordering::SeqCst) {
            eprintln!("[G-PY] 单测超过 10s，外层守护强制退出(124)");
            std::process::exit(124);
        }
    });
    TestGuard { _m: m, cancel }
}

/// pyflow.dll 未 stage 时明确 panic，不伪造通过（与 e/f 线一致）。
fn require_pyflow() {
    if let Err(error) = pyhost::runtime_status() {
        panic!(
            "pyflow.dll 未 stage，请先跑 tools\\stage-pyflow.ps1；原始错误: {error}"
        );
    }
}

fn compile(src: &str) -> PyScript {
    require_pyflow();
    PyScript::compile_named(src, "g_components_py.py").unwrap_or_else(|e| {
        panic!("Python 脚本编译/顶层执行失败: {e:?}")
    })
}

fn call(
    script: &mut PyScript,
    event: &str,
    args: &[Value],
    host: &mut ContractHost,
) -> Option<Value> {
    script
        .call_event(event, args, host)
        .unwrap_or_else(|e| panic!("Python 事件 {event} 执行失败: {e:?}"))
}

fn start(script: &mut PyScript, host: &mut ContractHost) -> Option<Value> {
    call(script, "start", &[Value::Num(0.016)], host)
}

fn key(script: &mut PyScript, code: &str, host: &mut ContractHost) -> Option<Value> {
    call(script, "key", &[Value::Str(code.to_string())], host)
}

fn tick(script: &mut PyScript, host: &mut ContractHost) -> Option<Value> {
    call(script, "tick", &[Value::Num(0.016)], host)
}

// ───────────────────────── 1. add/get/set/remove 往返 ─────────────────────────

#[test]
fn py_add_get_set_remove_roundtrip() {
    let _g = lock();
    let mut h = ContractHost::new();
    h.spawn(1, &["Mesh"]);

    let mut s = compile(
        r#"
def on_start(dt):
    e = Entity.self()
    rb = e.add_component("Rigidbody")
    e.set_component("Rigidbody", rb, "useGravity", True)
    e.set_component("Rigidbody", rb, "mass", 3.5)
    log("mass", e.get_component("Rigidbody", rb, "mass"))
    box = e.add_component("BoxCollider")
    e.set_component("BoxCollider", box, "size", [2, 1, 4])
    log("size", e.get_component("BoxCollider", box, "size"))
    e.remove_component("BoxCollider", box)
"#,
    );
    start(&mut s, &mut h);

    assert_eq!(h.count(1, "Rigidbody"), 1);
    assert!(h.flag(1, "Rigidbody", 0, "useGravity"), "useGravity 必须写成 true");
    assert_eq!(h.num(1, "Rigidbody", 0, "mass"), 3.5);
    assert_eq!(h.count(1, "BoxCollider"), 0, "remove 必须真删");
    assert!(
        h.lines.iter().any(|l| l == "mass 3.5"),
        "日志应有 mass 3.5，实际 {:?}",
        h.lines
    );
    assert!(
        h.lines.iter().any(|l| l == "size [2, 1, 4]"),
        "日志应有 size [2, 1, 4]，实际 {:?}",
        h.lines
    );
}

// ───────────────────────── 2. 简写 component_get/set/field ─────────────────────────

#[test]
fn py_shorthand_component_get_set_field() {
    let _g = lock();
    let mut h = ContractHost::new();
    h.spawn(1, &["Mesh"]);

    let mut s = compile(
        r#"
def on_start(dt):
    e = Entity.self()
    e.add_component("Rigidbody")
    e.component_set("Rigidbody", "mass", 2.5)
    a = e.component_get("Rigidbody", "mass")
    b = e.component_field("Rigidbody", "mass")
    log("a", a, "b", b)
"#,
    );
    start(&mut s, &mut h);

    assert_eq!(h.num(1, "Rigidbody", 0, "mass"), 2.5);
    assert!(
        h.lines.iter().any(|l| l == "a 2.5 b 2.5"),
        "简写读回应一致，实际 {:?}",
        h.lines
    );
}

// ───────────────────────── 3. 唯一组件重复 add 返回同一下标 ─────────────────────────

#[test]
fn py_unique_component_duplicate_add_returns_same_index() {
    let _g = lock();
    let mut h = ContractHost::new();
    h.spawn(1, &["Mesh"]);

    let mut s = compile(
        r#"
def on_start(dt):
    e = Entity.self()
    a = e.add_component("Rigidbody")
    b = e.add_component("Rigidbody")
    log("a", a, "b", b)
"#,
    );
    start(&mut s, &mut h);

    assert_eq!(h.count(1, "Rigidbody"), 1, "唯一组件不得产生第二个实例");
    assert_eq!(h.created.len(), 1, "只有第一次 add 进 created 账本");
    assert!(
        h.lines.iter().any(|l| l == "a 0 b 0"),
        "两次都应返回下标 0，实际 {:?}",
        h.lines
    );
}

// ───────────────────────── 4. 未知 kind：RuntimeError + 无副作用 ─────────────────────────

#[test]
fn py_unknown_kind_raises_runtime_error_without_side_effects() {
    let _g = lock();
    let mut h = ContractHost::new();
    h.spawn(1, &["Mesh"]);

    // 4a. Python 端捕获：异常类型必须是 RuntimeError，且宿主没有新建实例。
    let mut s = compile(
        r#"
def on_start(dt):
    e = Entity.self()
    try:
        e.add_component("NoSuchComponent")
        log("NO_RAISE")
    except RuntimeError as ex:
        log("CAUGHT", type(ex).__name__, str(ex))
"#,
    );
    start(&mut s, &mut h);

    assert_eq!(h.count(1, "NoSuchComponent"), 0);
    assert!(
        h.created.iter().all(|(_, k, _)| k != "NoSuchComponent"),
        "失败的 add 不得进 created 账本: {:?}",
        h.created
    );
    assert!(
        h.errors.iter().any(|e| e.starts_with("unknown_kind:NoSuchComponent")),
        "宿主应记录未知类型拒绝: {:?}",
        h.errors
    );
    assert!(
        h.lines
            .iter()
            .any(|l| l.starts_with("CAUGHT RuntimeError") && l.contains("NoSuchComponent")),
        "应捕获 RuntimeError 并带类型名/组件名，实际 {:?}",
        h.lines
    );
    assert!(
        !h.lines.iter().any(|l| l == "NO_RAISE"),
        "未知组件绝不能静默成功"
    );

    // 4b. 不捕获时，错误必须穿透成 BackendError::Runtime（而不是被吞成 None）。
    let mut h2 = ContractHost::new();
    h2.spawn(1, &["Mesh"]);
    let mut s2 = compile(
        "def on_start(dt):\n    Entity.self().add_component('NopeKind')\n",
    );
    let err = s2
        .call_event("start", &[Value::Num(0.016)], &mut h2)
        .expect_err("未捕获的未知组件必须让事件失败");
    match err {
        BackendError::Runtime(msg) => {
            assert!(msg.contains("NopeKind"), "错误应带组件名: {msg}");
        }
        other => panic!("期望 Runtime，实际 {other:?}"),
    }
    assert_eq!(h2.count(1, "NopeKind"), 0);
    assert!(h2.created.is_empty());
}

// ───────────────────────── 5. Physics.gravity property 实时读写 ─────────────────────────

#[test]
fn py_physics_gravity_property_read_write_no_cache() {
    let _g = lock();
    let mut h = ContractHost::new();
    h.spawn(1, &["Mesh"]);

    let mut s = compile(
        r#"
def on_start(dt):
    Physics.gravity = [0, -18, 0]
    a = Physics.gravity
    b = Physics.gravity
    log("g", a[1], b[1])
"#,
    );
    start(&mut s, &mut h);

    assert_eq!(h.gravity, [0.0, -18.0, 0.0]);
    // 两次读都必须真的打宿主（没有 Python 侧缓存）。
    let gets = h
        .calls
        .iter()
        .filter(|c| c.starts_with("get_gravity"))
        .count();
    assert_eq!(gets, 2, "每次 Physics.gravity 读都应触发宿主调用，实际 {:?}", h.calls);
    assert!(
        h.lines.iter().any(|l| l == "g -18 -18"),
        "实际日志 {:?}",
        h.lines
    );
}

// ───────────────────────── 6. 跳跃改 velocity.y（默认速度 6.0）─────────────────────────

#[test]
fn py_jump_sets_velocity_y() {
    let _g = lock();
    let mut h = ContractHost::new();
    h.spawn(1, &["Mesh", "Rigidbody"]);
    h.grounded.insert(1, true);

    let mut s = compile(
        r#"
def on_start(dt):
    e = Entity.self()
    ok = e.jump()
    v = e.velocity()
    log("ok", ok, "vy", v[1])
"#,
    );
    start(&mut s, &mut h);

    assert_eq!(h.velocity[&1][1], 6.0, "默认起跳速度应为 6.0");
    assert!(!h.grounded[&1], "起跳后应离开地面");
    assert!(
        h.lines.iter().any(|l| l == "ok true vy 6"),
        "实际 {:?}",
        h.lines
    );
}

// ───────────────────────── 7. jump.py 演示端到端 ─────────────────────────

const DEMO_JUMP: &str = include_str!("../../../projects/script_comp/scripts/jump.py");

#[test]
fn py_demo_jump_script_adds_rigidbody_boxcollider() {
    let _g = lock();
    let mut h = ContractHost::new();
    // 模型初始只有 Mesh，与 jump.becf 演示前提一致。
    h.spawn(1, &["Mesh"]);

    let mut s = compile(DEMO_JUMP);
    start(&mut s, &mut h);

    assert_eq!(h.count(1, "Rigidbody"), 1, "on_start 应加 Rigidbody");
    assert_eq!(h.count(1, "BoxCollider"), 1, "on_start 应加 BoxCollider");
    assert!(h.flag(1, "Rigidbody", 0, "useGravity"), "useGravity 必须为 true");
    assert_eq!(h.gravity, [0.0, -18.0, 0.0]);
    assert!(
        h.lines
            .iter()
            .any(|l| l.contains("未知组件已安全拒绝") && l.contains("NoSuchComponent")),
        "应捕获未知组件异常并打日志，实际 {:?}",
        h.lines
    );

    // 三个跳跃键都应能起跳（每次重置接地状态）。
    for code in ["Space", "W", "ArrowUp"] {
        h.grounded.insert(1, true);
        key(&mut s, code, &mut h);
        let vy = h.velocity.get(&1).map(|v| v[1]).unwrap_or(0.0);
        assert!(vy > 0.0, "{code} 起跳后 velocity.y 应为正，实际 {vy}");
    }

    tick(&mut s, &mut h);
    assert!(
        h.lines.iter().any(|l| l.contains("tick v")),
        "on_tick 应打 velocity 日志，实际 {:?}",
        h.lines
    );

    eprintln!("[G-PY] jump.py 关键日志：");
    for line in &h.lines {
        eprintln!("  {line}");
    }
}

// ───────────────────────── 8. AudioSource 字段全量往返（Unity 名归一）─────────────────────────

#[test]
fn py_audio_fields_full_roundtrip_with_unity_aliases() {
    let _g = lock();
    let mut h = ContractHost::new();
    h.spawn(1, &["Mesh"]);

    let mut s = compile(
        r#"
def on_start(dt):
    e = Entity.self()
    a = e.add_component("AudioSource")
    e.set_component("AudioSource", a, "clip", "bgm.ogg")
    e.set_component("AudioSource", a, "volume", 0.8)
    e.set_component("AudioSource", a, "pitch", 1.25)
    e.set_component("AudioSource", a, "loop", True)
    e.set_component("AudioSource", a, "mute", False)
    e.set_component("AudioSource", a, "play_on_awake", True)
    e.set_component("AudioSource", a, "spatial_blend", 0.5)
    e.set_component("AudioSource", a, "min_distance", 2.0)
    e.set_component("AudioSource", a, "max_distance", 40.0)
    log("loop", e.get_component("AudioSource", a, "loop"))
    log("min", e.get_component("AudioSource", a, "min_distance"))
    log("max", e.get_component("AudioSource", a, "max_distance"))
"#,
    );
    start(&mut s, &mut h);

    assert_eq!(h.count(1, "AudioSource"), 1, "AudioSource 应归一为 Audio 实例");
    assert_eq!(
        h.field(1, "Audio", 0, "clip").map(|v| v.as_str()),
        Some("bgm.ogg".to_string())
    );
    assert_eq!(h.num(1, "Audio", 0, "volume"), 0.8);
    assert_eq!(h.num(1, "Audio", 0, "pitch"), 1.25);
    assert!(h.flag(1, "Audio", 0, "looping"), "loop 必须归一到 looping");
    assert!(!h.flag(1, "Audio", 0, "mute"));
    assert!(h.flag(1, "Audio", 0, "play_on_awake"));
    assert_eq!(h.num(1, "Audio", 0, "spatial_blend"), 0.5);
    assert_eq!(h.num(1, "Audio", 0, "min_dist"), 2.0, "min_distance 归一到 min_dist");
    assert_eq!(h.num(1, "Audio", 0, "max_dist"), 40.0, "max_distance 归一到 max_dist");

    // log 走 Value::as_str，Python bool 渲染为小写 true/false。
    assert!(h.lines.iter().any(|l| l == "loop true"), "{:?}", h.lines);
    assert!(h.lines.iter().any(|l| l == "min 2"), "{:?}", h.lines);
    assert!(h.lines.iter().any(|l| l == "max 40"), "{:?}", h.lines);
}

// ───────────────────────── 9. 声部状态流转 play/pause/resume/stop ─────────────────────────

#[test]
fn py_audio_voice_state_transitions() {
    let _g = lock();
    let mut h = ContractHost::new();
    h.spawn(1, &["Mesh"]);

    // 注意：直接 FFI 编译用 optimize=2，Python `assert` 会被整体剥离，
    // 因此这里不写 Python assert，改为分事件调用 + Rust 侧宿主状态断言。
    let mut s = compile(
        r#"
def on_play(dt):
    e = Entity.self()
    a = e.add_component("AudioSource")
    e.set_component("AudioSource", a, "clip", "bgm.ogg")
    return e.play()

def on_pause(dt):
    Entity.self().pause()

def on_resume(dt):
    Entity.self().resume()

def on_stop(dt):
    Entity.self().stop()
"#,
    );

    let dt = [Value::Num(0.016)];
    let play_ret = call(&mut s, "play", &dt, &mut h);
    assert_eq!(play_ret.map(|v| v.num()), Some(1.0), "play 应返回 1");
    assert_eq!(h.plays, 1);
    assert!(!h.voices[&1].paused, "播放后应为未暂停");

    call(&mut s, "pause", &dt, &mut h);
    assert!(h.voices[&1].paused, "pause 后应暂停");

    call(&mut s, "resume", &dt, &mut h);
    assert!(!h.voices[&1].paused, "resume 后应恢复");

    call(&mut s, "stop", &dt, &mut h);
    assert_eq!(h.stops, 1);
    assert!(h.voices.is_empty(), "stop 后声部应移除");
}

// ───────────────────────── 10. 缺 clip：返回 0 / RuntimeError，dropped 增加 ─────────────────────────

#[test]
fn py_audio_missing_clip_raises_and_counts_dropped() {
    let _g = lock();
    let mut h = ContractHost::new();
    h.spawn(1, &["Mesh"]);

    let mut s = compile(
        r#"
def on_start(dt):
    e = Entity.self()
    a = e.add_component("AudioSource")
    e.set_component("AudioSource", a, "clip", "")
    try:
        e.play()
        log("NO_RAISE")
    except RuntimeError as ex:
        log("CAUGHT", str(ex))
"#,
    );
    start(&mut s, &mut h);

    assert_eq!(h.dropped, 1, "缺 clip 必须计入 dropped");
    assert_eq!(h.plays, 0, "缺 clip 不得计为播放");
    assert!(
        h.errors.iter().any(|e| e.starts_with("audio_play_no_clip:1")),
        "宿主应记录缺 clip: {:?}",
        h.errors
    );
    assert!(
        h.lines.iter().any(|l| l.starts_with("CAUGHT") && l.contains("clip")),
        "Python 应捕获 RuntimeError: {:?}",
        h.lines
    );
    assert!(!h.lines.iter().any(|l| l == "NO_RAISE"));
}

// ───────────────────────── 11. one_shot 不占 AudioSource 播放槽 ─────────────────────────

#[test]
fn py_audio_one_shot_does_not_occupy_voice_slot() {
    let _g = lock();
    let mut h = ContractHost::new();
    h.spawn(1, &["Mesh"]);

    let mut s = compile(
        r#"
def on_start(dt):
    e = Entity.self()
    a = e.add_component("AudioSource")
    e.set_component("AudioSource", a, "clip", "bgm.ogg")
    e.play()
    e.play_one_shot("hit.ogg", 0.9)
"#,
    );
    start(&mut s, &mut h);

    assert_eq!(h.one_shots, 1);
    assert_eq!(h.plays, 2, "play 与 one_shot 各计一次");
    assert_eq!(h.voices.len(), 1, "one_shot 不得占用/替换 AudioSource 声部槽");
    assert_eq!(h.voices[&1].clip, "bgm.ogg");
}

// ───────────────────────── 12. AudioListener.volume property + 钳制 ─────────────────────────

#[test]
fn py_audio_listener_volume_property_read_write() {
    let _g = lock();
    let mut h = ContractHost::new();
    h.spawn(1, &["Mesh"]);

    let mut s = compile(
        r#"
def on_start(dt):
    AudioListener.volume = 0.4
    a = AudioListener.volume
    b = AudioListener.volume
    log("a", a, "b", b)
    AudioListener.volume = 3.0
    c = AudioListener.volume
    log("c", c)
"#,
    );
    start(&mut s, &mut h);

    assert_eq!(h.listener_volume, 1.0, "越界音量必须钳制到 1.0");
    let gets = h
        .calls
        .iter()
        .filter(|c| c.starts_with("audio_listener_volume"))
        .count();
    assert_eq!(gets, 3, "三次读都应打宿主（不缓存），实际 {:?}", h.calls);
    assert!(h.lines.iter().any(|l| l == "a 0.4 b 0.4"), "{:?}", h.lines);
    assert!(h.lines.iter().any(|l| l == "c 1"), "{:?}", h.lines);
}

// ───────────────────────── 13. audio.py 演示端到端 ─────────────────────────

const DEMO_AUDIO: &str = include_str!("../../../projects/script_comp/scripts/audio.py");

#[test]
fn py_demo_audio_script_runs_on_start() {
    let _g = lock();
    let mut h = ContractHost::new();
    h.spawn(1, &["Mesh"]);

    let mut s = compile(DEMO_AUDIO);
    start(&mut s, &mut h);

    assert_eq!(h.count(1, "AudioSource"), 1, "应运行期加 AudioSource");
    assert_eq!(
        h.field(1, "Audio", 0, "clip").map(|v| v.as_str()),
        Some("audio/bgm_home.ogg".to_string())
    );
    assert_eq!(h.num(1, "Audio", 0, "volume"), 0.8);
    assert!(h.flag(1, "Audio", 0, "looping"), "loop=true 应归一为 looping");
    assert_eq!(h.num(1, "Audio", 0, "min_dist"), 2.0);
    assert_eq!(h.num(1, "Audio", 0, "max_dist"), 40.0);
    assert_eq!(h.listener_volume, 0.7);

    assert_eq!(h.plays, 2, "play + one_shot");
    assert_eq!(h.stops, 1);
    assert_eq!(h.one_shots, 1);
    assert_eq!(h.dropped, 1, "清空 clip 后播放应被丢弃计数");
    assert!(h.voices.is_empty(), "stop 后无声部");

    assert!(
        h.lines.iter().any(|l| l.contains("audio_stats")),
        "应打印 audio_stats，实际 {:?}",
        h.lines
    );
    // 演示用 str(err) 记录拒绝原因（消息里带 audio_play/缺 clip）；
    // 异常类型 RuntimeError 由专门的用例 4/10 断言。
    assert!(
        h.lines
            .iter()
            .any(|l| l.contains("play_without_clip") && l.contains("clip")),
        "缺 clip 应被捕获并打日志，实际 {:?}",
        h.lines
    );

    // on_tick 在 stop 之后 audio_state 为 None，脚本必须能容忍（不报错）。
    tick(&mut s, &mut h);

    eprintln!("[G-PY] audio.py 关键日志：");
    for line in &h.lines {
        eprintln!("  {line}");
    }
}
