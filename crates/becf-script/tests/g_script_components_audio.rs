//! 组件反射 · 音频（BECF 语言路径）。
//!
//! 验证 `add_component("AudioSource")` + Unity 字段全量 + 播放控制
//! `audio_play/stop/pause/resume/play_one_shot` + `AudioListener.volume`。
//! 宿主是 `support/contract_host.rs`（引擎 `audio.rs` / `AudioComp` 契约的替身）。
//!
//! 运行：`cargo test -p becf-script --test g_script_components_audio`

#[path = "support/contract_host.rs"]
mod contract_host;

use becf_script::compiler::compile_named;
use becf_script::{Host, Program, Value, Vm};
use contract_host::ContractHost;

const DEMO: &str = include_str!("../../../projects/script_comp/scripts/audio.becf");

fn compile(src: &str, file: &str) -> Program {
    compile_named(src, file).unwrap_or_else(|es| {
        panic!(
            "{file} 必须可编译:\n{}",
            es.iter().map(|e| e.to_string()).collect::<Vec<_>>().join("\n")
        )
    })
}

fn run(src: &str, file: &str, event: &str, args: &[Value], host: &mut ContractHost) {
    let prog = compile(src, file);
    let mut vm = Vm::new(&prog);
    vm.run_init(&prog, host).expect("init 失败");
    vm.call_event(&prog, event, args, host)
        .unwrap_or_else(|e| panic!("{file}:{event} 执行失败：{e}"));
}

#[test]
fn becf_audio_source_full_unity_fields() {
    let mut h = ContractHost::new();
    h.spawn(1, &["Mesh"]);
    let src = r#"
        on start(dt) {
            var me = entity_id();
            var a = add_component(me, "AudioSource");
            set_component(me, "AudioSource", a, "clip", "audio/bgm.ogg");
            set_component(me, "AudioSource", a, "volume", 0.5);
            set_component(me, "AudioSource", a, "pitch", 1.25);
            set_component(me, "AudioSource", a, "loop", true);
            set_component(me, "AudioSource", a, "mute", true);
            set_component(me, "AudioSource", a, "play_on_awake", true);
            set_component(me, "AudioSource", a, "spatial_blend", 0.25);
            set_component(me, "AudioSource", a, "min_distance", 3.0);
            set_component(me, "AudioSource", a, "max_distance", 60.0);
            log("clip", get_component(me, "AudioSource", a, "clip"));
        }
    "#;
    run(src, "audio_fields.becf", "start", &[Value::Num(0.016)], &mut h);

    assert_eq!(h.count(1, "AudioSource"), 1, "AudioSource 必须真进世界");
    assert_eq!(h.field(1, "Audio", 0, "clip").unwrap().as_str(), "audio/bgm.ogg");
    assert_eq!(h.num(1, "Audio", 0, "volume"), 0.5);
    assert_eq!(h.num(1, "Audio", 0, "pitch"), 1.25);
    assert!(h.flag(1, "Audio", 0, "looping"), "loop 应归一到 looping");
    assert!(h.flag(1, "Audio", 0, "mute"));
    assert!(h.flag(1, "Audio", 0, "play_on_awake"));
    assert_eq!(h.num(1, "Audio", 0, "spatial_blend"), 0.25);
    assert_eq!(h.num(1, "Audio", 0, "min_dist"), 3.0, "min_distance 应归一到 min_dist");
    assert_eq!(h.num(1, "Audio", 0, "max_dist"), 60.0, "max_distance 应归一到 max_dist");
    assert!(h.errors.is_empty(), "不应有失败：{:?}", h.errors);
}

#[test]
fn becf_audio_play_pause_resume_stop() {
    let mut h = ContractHost::new();
    h.spawn(2, &["Mesh"]);
    let src = r#"
        on start(dt) {
            var me = entity_id();
            var a = add_component(me, "AudioSource");
            set_component(me, "AudioSource", a, "clip", "audio/bgm.ogg");
            log("play", audio_play(me));
            log("pause", audio_pause(me));
            log("state_paused", audio_state(me));
            log("resume", audio_resume(me));
            log("stop", audio_stop(me));
            log("stats", audio_stats());
        }
    "#;
    run(src, "audio_ctl.becf", "start", &[Value::Num(0.016)], &mut h);

    assert_eq!(h.plays, 1);
    assert_eq!(h.stops, 1);
    assert!(h.voices.is_empty(), "stop 后不应还有声部");
    assert!(h.lines.iter().any(|l| l.starts_with("play 1")));
    assert!(h.lines.iter().any(|l| l.starts_with("resume 1")));
    assert!(h.lines.iter().any(|l| l.starts_with("stop 1")));
    assert!(
        h.lines.iter().any(|l| l.starts_with("stats") && l.contains("plays")),
        "stats 应打印统计：{:?}",
        h.lines
    );
}

#[test]
fn becf_audio_missing_clip_is_safe_zero() {
    let mut h = ContractHost::new();
    h.spawn(3, &["Mesh"]);
    let src = r#"
        on start(dt) {
            var me = entity_id();
            add_component(me, "AudioSource");
            log("play_no_clip", audio_play(me));
            log("one_shot_no_clip", audio_play_one_shot(me, "", 1.0));
        }
    "#;
    run(src, "audio_empty.becf", "start", &[Value::Num(0.016)], &mut h);
    assert!(h.lines.iter().any(|l| l == "play_no_clip 0"), "缺 clip 必须返回 0");
    assert_eq!(h.plays, 0, "不许假装播放成功");
    assert!(h.errors.iter().any(|e| e.starts_with("audio_play_no_clip")));
    assert_eq!(h.dropped, 2);
}

#[test]
fn becf_audio_listener_volume_and_one_shot() {
    let mut h = ContractHost::new();
    h.spawn(4, &["Mesh"]);
    let src = r#"
        on start(dt) {
            var me = entity_id();
            add_component(me, "AudioSource");
            set_audio_listener_volume(0.35);
            log("lv", audio_listener_volume());
            log("oneshot", audio_play_one_shot(me, "audio/sfx/hit.ogg", 0.9));
        }
    "#;
    run(src, "audio_listener.becf", "start", &[Value::Num(0.016)], &mut h);
    assert_eq!(h.listener_volume, 0.35);
    assert_eq!(h.one_shots, 1);
    assert!(h.voices.is_empty(), "一次性音效不占 AudioSource 播放槽");
}

fn dump(h: &ContractHost) {
    // `--nocapture` 时把宿主日志原样打出来，作为“命令 + 日志 + 运行统计”证据。
    for line in &h.lines {
        println!("[becf] {line}");
    }
    println!(
        "[stats] plays={} stops={} one_shots={} dropped={} voices={}",
        h.plays,
        h.stops,
        h.one_shots,
        h.dropped,
        h.voices.len()
    );
    for e in &h.errors {
        println!("[error] {e}");
    }
}

#[test]
fn becf_audio_demo_end_to_end() {
    let mut h = ContractHost::new();
    h.spawn(1, &["Mesh"]);
    run(DEMO, "projects/script_comp/scripts/audio.becf", "start", &[Value::Num(0.016)], &mut h);
    dump(&h);

    assert_eq!(h.count(1, "AudioSource"), 1);
    assert_eq!(h.field(1, "Audio", 0, "clip").unwrap().as_str(), "audio/bgm_home.ogg");
    assert!(h.flag(1, "Audio", 0, "looping"));
    assert_eq!(h.listener_volume, 0.7);
    assert!(h.plays >= 2, "至少 play + one_shot 各一次，实际 {}", h.plays);
    assert_eq!(h.one_shots, 1);
    assert!(h.stops >= 1);
    // 演示里故意清空 clip 再播 → 必须记一次丢弃。
    assert!(h.dropped >= 1, "缺 clip 应记 dropped，实际 {}", h.dropped);
    assert!(
        h.lines.iter().any(|l| l.contains("audio_stats")),
        "演示应打印统计：{:?}",
        h.lines
    );
    // 唯一组件：第二次 add 返回同一实例，不产生第二个。
    assert_eq!(h.count(1, "AudioSource"), 1);
}
