//! 组件反射 · Lua 事件脚本路径（`docs/port/脚本组件引用-三语言-20261213.md`）。
//!
//! 覆盖：
//! * Entity 冒号方法与扁平全局函数的 add/get/set/remove 往返；
//! * component_get/component_set/component_field 的 index=0 简写；
//! * 唯一组件重复 add 返回同一下标；
//! * 未知 kind 经 dispatch 抛 Lua 运行期错误，pcall 可捕获且宿主无副作用；
//! * Physics.gravity 的 metatable 实时读写；
//! * 跳跃改 velocity.y；
//! * 音频：Unity 字段全量往返（loop/min_distance 归一）、play/pause/resume/stop
//!   声部状态、缺 clip 失败且 dropped 增加、one_shot 不占播放槽、AudioListener.volume；
//! * include_str! 载入 jump.lua / audio.lua 跑 on_start/on_key。
//!
//! 宿主用 `support/contract_host.rs`（引擎 runtime_api 契约的测试替身）。
//!
//! 运行：`cargo test -p becf-script --test g_script_components_lua`

#[path = "support/contract_host.rs"]
mod contract_host;

use becf_script::{CompiledScript, LuaScript, Value};
use contract_host::ContractHost;

const JUMP_DEMO: &str = include_str!("../../../projects/script_comp/scripts/jump.lua");
const AUDIO_DEMO: &str = include_str!("../../../projects/script_comp/scripts/audio.lua");

/// 编译并跑一个 Lua 事件；事件内部错误直接 panic（需要 pcall 的用例自行捕获）。
fn run(src: &str, event: &str, args: &[Value], host: &mut ContractHost) {
    let mut script = LuaScript::compile(src).expect("Lua 脚本必须编译通过");
    script
        .call_event(event, args, host)
        .unwrap_or_else(|e| panic!("{event} 事件执行失败: {e}"));
}

fn run_start(src: &str, host: &mut ContractHost) {
    run(src, "start", &[], host);
}

// ───────────────────────── 组件：往返 / 简写 / 唯一 / 未知 ─────────────────────────

#[test]
fn lua_entity_methods_add_get_set_remove_roundtrip() {
    let mut h = ContractHost::new();
    h.spawn(1, &["Mesh"]);

    let src = r#"
        function on_start()
            local e = Entity.self()
            local rb = e:add_component("Rigidbody")
            log("rb", rb)
            e:set_component("Rigidbody", rb, "useGravity", true)
            log("g", e:get_component("Rigidbody", rb, "useGravity"))
            e:set_component("Rigidbody", rb, "mass", 3.5)
            log("m", e:get_component("Rigidbody", rb, "mass"))

            local box = e:add_component("BoxCollider")
            e:set_component("BoxCollider", box, "size", {2, 1, 4})
            log("s", e:get_component("BoxCollider", box, "size"))

            e:remove_component("BoxCollider", box)
            log("after", e:get_component("BoxCollider", 0, "size"))
        end
    "#;
    run_start(src, &mut h);

    assert_eq!(h.count(1, "Rigidbody"), 1);
    assert!(h.flag(1, "Rigidbody", 0, "useGravity"), "useGravity 必须写成 true");
    assert_eq!(h.num(1, "Rigidbody", 0, "mass"), 3.5);
    assert_eq!(h.count(1, "BoxCollider"), 0, "remove_component 必须真删");
    assert!(h.lines.iter().any(|l| l == "rb 0"), "实际日志: {:?}", h.lines);
    assert!(
        h.lines.iter().any(|l| l == "g true"),
        "useGravity 读回应为 true，实际: {:?}",
        h.lines
    );
}

#[test]
fn lua_global_functions_and_shorthand_index_zero() {
    let mut h = ContractHost::new();
    h.spawn(1, &["Mesh", "Rigidbody"]);

    let src = r#"
        function on_start()
            -- 扁平全局函数（首参 entity）。
            set_component(1, "Rigidbody", 0, "mass", 2.25)
            log("mass", get_component(1, "Rigidbody", 0, "mass"))

            -- component_* 是 index=0 简写；component_field 与 component_get 同义。
            component_set(1, "Rigidbody", "drag", 0.5)
            log("drag", component_get(1, "Rigidbody", "drag"))
            log("field", component_field(1, "Rigidbody", "drag"))

            -- remove 省略 index 时删第一个。
            local box = add_component(1, "BoxCollider")
            log("box", box)
            remove_component(1, "BoxCollider")
            log("box_count", 0)
        end
    "#;
    run_start(src, &mut h);

    assert_eq!(h.num(1, "Rigidbody", 0, "mass"), 2.25);
    assert_eq!(h.num(1, "Rigidbody", 0, "drag"), 0.5);
    assert_eq!(h.count(1, "BoxCollider"), 0);
    assert!(h.lines.iter().any(|l| l == "mass 2.25"));
    assert!(h.lines.iter().any(|l| l == "drag 0.5"));
    assert!(h.lines.iter().any(|l| l == "field 0.5"));
}

#[test]
fn lua_unique_component_duplicate_add_returns_same_index() {
    let mut h = ContractHost::new();
    h.spawn(2, &["Mesh"]);

    let src = r#"
        function on_start()
            local e = Entity(2)
            local a = e:add_component("Rigidbody")
            local b = e:add_component("Rigidbody")
            log("a", a, "b", b)
        end
    "#;
    run_start(src, &mut h);

    assert_eq!(h.count(2, "Rigidbody"), 1, "唯一组件不得产生第二个实例");
    assert!(
        h.lines.iter().any(|l| l == "a 0 b 0"),
        "两次都应返回 0，实际: {:?}",
        h.lines
    );
}

#[test]
fn lua_unknown_kind_throws_catchable_without_side_effects() {
    let mut h = ContractHost::new();
    h.spawn(3, &["Mesh"]);

    let src = r#"
        function on_start()
            local e = Entity(3)
            local ok, err = pcall(function()
                e:add_component("NoSuchComponent")
            end)
            log("method_pcall", tostring(ok), tostring(err))

            local ok2, err2 = pcall(function()
                add_component(3, "AlsoBad")
            end)
            log("global_pcall", tostring(ok2), tostring(err2))
        end
    "#;
    run_start(src, &mut h);

    // 未知类型不得写入世界、不得进 created 账本。
    assert_eq!(h.count(3, "NoSuchComponent"), 0);
    assert_eq!(h.count(3, "AlsoBad"), 0);
    assert!(h.created.is_empty(), "失败的 add 不得记 created: {:?}", h.created);
    assert!(
        h.errors.iter().any(|e| e.starts_with("unknown_kind:NoSuchComponent")),
        "宿主应记录未知类型: {:?}",
        h.errors
    );
    assert!(
        h.lines
            .iter()
            .any(|l| l.starts_with("method_pcall false") && l.contains("NoSuchComponent")),
        "pcall 必须捕获带组件名的错误，实际: {:?}",
        h.lines
    );
    assert!(
        h.lines
            .iter()
            .any(|l| l.starts_with("global_pcall false") && l.contains("AlsoBad")),
        "全局函数路径同样要抛错，实际: {:?}",
        h.lines
    );
}

// ───────────────────────── 物理：重力 / 跳跃 / 速度 ─────────────────────────

#[test]
fn lua_physics_gravity_metatable_and_globals() {
    let mut h = ContractHost::new();
    h.spawn(1, &["Mesh"]);

    let src = r#"
        function on_start()
            local g0 = Physics.gravity
            log("g0", g0[1], g0[2], g0[3])

            Physics.gravity = {0, -18, 0}
            local g1 = Physics.gravity
            log("g1", g1[1], g1[2], g1[3])

            set_gravity(0, -20, 0)
            local g2 = get_gravity()
            log("g2", g2[1], g2[2], g2[3])
        end
    "#;
    run_start(src, &mut h);

    assert_eq!(h.gravity, [0.0, -20.0, 0.0]);
    assert!(h.lines.iter().any(|l| l == "g0 0 -9.81 0"));
    assert!(h.lines.iter().any(|l| l == "g1 0 -18 0"));
    assert!(h.lines.iter().any(|l| l == "g2 0 -20 0"));
}

#[test]
fn lua_jump_sets_velocity_y_and_set_velocity_accepts_triple() {
    let mut h = ContractHost::new();
    h.spawn(4, &["Mesh", "Rigidbody"]);
    h.grounded.insert(4, true);

    let src = r#"
        function on_start()
            local e = Entity(4)
            local jumped = e:jump(7.4)
            log("jumped", tostring(jumped))
            local v = e:velocity()
            log("v", v[1], v[2], v[3])

            -- 三个标量参数与表参数都要支持。
            e:set_velocity(1, 2, 3)
            local v2 = e:velocity()
            log("v2", v2[1], v2[2], v2[3])

            e:set_velocity({x = 4, y = 5, z = 6})
            local v3 = e:velocity()
            log("v3", v3[1], v3[2], v3[3])

            log("grounded", tostring(e:is_grounded()))
        end
    "#;
    run_start(src, &mut h);

    assert_eq!(h.velocity[&4], [4.0, 5.0, 6.0]);
    assert!(!h.grounded[&4], "起跳后应离开地面");
    assert!(h.lines.iter().any(|l| l == "jumped true"));
    assert!(h.lines.iter().any(|l| l == "v 0 7.4 0"));
    assert!(h.lines.iter().any(|l| l == "v2 1 2 3"));
    assert!(h.lines.iter().any(|l| l == "v3 4 5 6"));
    assert!(h.lines.iter().any(|l| l == "grounded false"));
}

// ───────────────────────── 音频：字段 / 声部 / 监听器 ─────────────────────────

#[test]
fn lua_audio_unity_fields_roundtrip_and_normalize() {
    let mut h = ContractHost::new();
    h.spawn(1, &["Mesh"]);

    let src = r#"
        function on_start()
            local e = Entity(1)
            local a = e:add_component("AudioSource")
            e:set_component("AudioSource", a, "clip", "bgm.ogg")
            e:set_component("AudioSource", a, "volume", 0.8)
            e:set_component("AudioSource", a, "pitch", 1.25)
            e:set_component("AudioSource", a, "loop", true)
            e:set_component("AudioSource", a, "mute", false)
            e:set_component("AudioSource", a, "play_on_awake", true)
            e:set_component("AudioSource", a, "spatial_blend", 0.5)
            e:set_component("AudioSource", a, "min_distance", 2.0)
            e:set_component("AudioSource", a, "max_distance", 40.0)

            log("clip", e:get_component("AudioSource", a, "clip"))
            log("loop", e:get_component("AudioSource", a, "loop"))
            log("min", e:get_component("AudioSource", a, "min_distance"))
            log("max", e:get_component("AudioSource", a, "max_distance"))
        end
    "#;
    run_start(src, &mut h);

    assert_eq!(h.count(1, "Audio"), 1, "AudioSource 必须归一到 Audio 组件");
    assert_eq!(h.num(1, "Audio", 0, "volume"), 0.8);
    assert_eq!(h.num(1, "Audio", 0, "pitch"), 1.25);
    assert!(h.flag(1, "Audio", 0, "loop"));
    assert!(!h.flag(1, "Audio", 0, "mute"));
    assert!(h.flag(1, "Audio", 0, "play_on_awake"));
    assert_eq!(h.num(1, "Audio", 0, "spatial_blend"), 0.5);
    assert_eq!(h.num(1, "Audio", 0, "min_distance"), 2.0);
    assert_eq!(h.num(1, "Audio", 0, "max_distance"), 40.0);

    // 归一必须真的落到 schema 字段名上（而不是只在读取时临时映射）。
    let fields = &h.world[&1]["Audio"][0].fields;
    assert!(fields.contains_key("looping"), "loop 应写成 looping");
    assert!(!fields.contains_key("loop"), "不应残留 Unity 别名 loop");
    assert!(fields.contains_key("min_dist"), "min_distance 应写成 min_dist");
    assert!(!fields.contains_key("min_distance"));
    assert!(fields.contains_key("max_dist"), "max_distance 应写成 max_dist");
    assert!(!fields.contains_key("max_distance"));

    assert!(h.lines.iter().any(|l| l == "clip bgm.ogg"));
    assert!(h.lines.iter().any(|l| l == "loop true"));
    assert!(h.lines.iter().any(|l| l == "min 2"));
    assert!(h.lines.iter().any(|l| l == "max 40"));
}

#[test]
fn lua_audio_play_pause_resume_stop_state() {
    let mut h = ContractHost::new();
    h.spawn(1, &["Mesh", "Audio"]);

    let src = r#"
        function on_start()
            local e = Entity(1)
            e:set_component("AudioSource", 0, "clip", "bgm.ogg")
            log("play", e:play())
            local st = e:audio_state()
            log("state", tostring(st.playing), st.clip)
            log("pause", e:pause())
            local paused = e:audio_state()
            log("paused", tostring(paused.paused))
            log("resume", e:resume())
            log("stop", e:stop())
        end
    "#;
    run_start(src, &mut h);

    assert_eq!(h.plays, 1);
    assert_eq!(h.stops, 1);
    assert!(h.voices.is_empty(), "stop 后声部应移除");
    assert!(h.lines.iter().any(|l| l == "play 1"));
    assert!(h.lines.iter().any(|l| l == "state true bgm.ogg"));
    assert!(h.lines.iter().any(|l| l == "paused true"));
    assert!(h.lines.iter().any(|l| l == "stop 1"));
}

#[test]
fn lua_audio_missing_clip_throws_and_increments_dropped() {
    let mut h = ContractHost::new();
    h.spawn(1, &["Mesh", "Audio"]); // clip 默认空串

    let src = r#"
        function on_start()
            local ok, err = pcall(function()
                Entity(1):play()
            end)
            log("pcall", tostring(ok), tostring(err))
        end
    "#;
    run_start(src, &mut h);

    assert_eq!(h.dropped, 1, "缺 clip 必须计入 dropped");
    assert_eq!(h.plays, 0, "失败的播放不得计入 plays");
    assert!(
        h.errors.iter().any(|e| e.starts_with("audio_play_no_clip:1")),
        "宿主应记录缺 clip: {:?}",
        h.errors
    );
    assert!(
        h.lines
            .iter()
            .any(|l| l.starts_with("pcall false") && l.contains("clip")),
        "错误必须可被 pcall 捕获且提示 clip，实际: {:?}",
        h.lines
    );
}

#[test]
fn lua_audio_one_shot_does_not_occupy_source_voice_slot() {
    let mut h = ContractHost::new();
    h.spawn(1, &["Mesh", "Audio"]);

    let src = r#"
        function on_start()
            local e = Entity(1)
            e:set_component("AudioSource", 0, "clip", "bgm.ogg")
            e:play()
            log("one_shot", e:play_one_shot("hit.ogg", 0.9))
        end
    "#;
    run_start(src, &mut h);

    assert_eq!(h.one_shots, 1);
    assert_eq!(h.plays, 2, "替身把 one_shot 也计入 plays（统计口径）");
    assert_eq!(h.voices.len(), 1, "one_shot 不得占用 AudioSource 播放槽：源声部仍只有 1 个");
    assert!(h.lines.iter().any(|l| l == "one_shot 1"));
}

#[test]
fn lua_audio_listener_volume_metatable_clamps_and_globals() {
    let mut h = ContractHost::new();
    h.spawn(1, &["Mesh"]);

    let src = r#"
        function on_start()
            AudioListener.volume = 0.5
            log("v", AudioListener.volume)
            AudioListener.volume = 3.0
            log("hi", AudioListener.volume)
            AudioListener.volume = -2.0
            log("lo", AudioListener.volume)

            set_audio_listener_volume(0.25)
            log("g", audio_listener_volume())
        end
    "#;
    run_start(src, &mut h);

    assert_eq!(h.listener_volume, 0.25);
    assert!(h.lines.iter().any(|l| l == "v 0.5"));
    assert!(h.lines.iter().any(|l| l == "hi 1"), "越界上钳到 1: {:?}", h.lines);
    assert!(h.lines.iter().any(|l| l == "lo 0"), "越界下钳到 0: {:?}", h.lines);
    assert!(h.lines.iter().any(|l| l == "g 0.25"));
}

// ───────────────────────── 演示脚本（include_str! 真跑） ─────────────────────────

#[test]
fn lua_demo_jump_script_adds_components_and_jumps() {
    let mut h = ContractHost::new();
    // 演示语义：模型初始只有 Mesh，start 里补 Rigidbody + BoxCollider。
    h.spawn(1, &["Mesh"]);

    run(JUMP_DEMO, "start", &[], &mut h);

    assert_eq!(h.count(1, "Rigidbody"), 1);
    assert_eq!(h.count(1, "BoxCollider"), 1);
    assert!(h.flag(1, "Rigidbody", 0, "useGravity"), "useGravity=true");
    assert_eq!(h.gravity, [0.0, -18.0, 0.0]);
    assert!(
        h.lines.iter().any(|l| l.contains("add_component(Rigidbody) -> 0")),
        "应有 Rigidbody 下标日志: {:?}",
        h.lines
    );
    assert!(
        h.lines
            .iter()
            .any(|l| l.contains("未知组件已安全拒绝") && l.contains("NoSuchComponent")),
        "未知组件必须被 pcall 安全处理并打日志: {:?}",
        h.lines
    );

    // 落地后按 Space：velocity.y 变正。
    h.grounded.insert(1, true);
    run(
        JUMP_DEMO,
        "key",
        &[Value::Str("Space".into())],
        &mut h,
    );
    let vy = h.velocity.get(&1).map(|v| v[1]).unwrap_or(0.0);
    assert!(vy > 0.0, "跳跃应把 velocity.y 设成正数，实际 {vy}");
    assert!(h.lines.iter().any(|l| l.contains("jumped")));

    // tick 事件能跑通并打 velocity 日志。
    run(JUMP_DEMO, "tick", &[Value::Num(0.016)], &mut h);
    assert!(h.lines.iter().any(|l| l.contains("tick v")));
}

#[test]
fn lua_demo_audio_script_full_flow() {
    let mut h = ContractHost::new();
    h.spawn(1, &["Mesh"]);

    run(AUDIO_DEMO, "start", &[], &mut h);

    assert_eq!(h.count(1, "Audio"), 1, "start 应加 AudioSource（归一为 Audio）");
    assert_eq!(h.num(1, "Audio", 0, "volume"), 0.8);
    assert_eq!(h.num(1, "Audio", 0, "pitch"), 1.0);
    assert!(h.flag(1, "Audio", 0, "loop"));
    assert!(!h.flag(1, "Audio", 0, "mute"));
    assert!(h.flag(1, "Audio", 0, "play_on_awake"));
    assert_eq!(h.num(1, "Audio", 0, "min_distance"), 2.0);
    assert_eq!(h.num(1, "Audio", 0, "max_distance"), 40.0);
    assert_eq!(h.listener_volume, 0.7);

    // play→pause→resume→one_shot→stop；缺 clip 的 play 被 pcall 拦下并 dropped+1。
    assert_eq!(h.plays, 2, "源播放 + one_shot 各计一次");
    assert_eq!(h.stops, 1);
    assert_eq!(h.one_shots, 1);
    assert_eq!(h.dropped, 1);
    assert!(h.voices.is_empty());

    assert!(
        h.lines
            .iter()
            .any(|l| l.contains("play_without_clip") && l.contains("缺 clip")),
        "缺 clip 的真实错误文本应进日志: {:?}",
        h.lines
    );
    assert!(
        h.lines.iter().any(|l| l.contains("audio_stats")),
        "应打印 audio_stats: {:?}",
        h.lines
    );

    // on_tick 在无声部时也不能因 nil 索引崩溃。
    run(AUDIO_DEMO, "tick", &[Value::Num(0.016)], &mut h);
}
