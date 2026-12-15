//! 组件反射 · BECF 语言路径（`docs/port/脚本组件引用-三语言-20261213.md`）。
//!
//! 验证 BECF 脚本通过宿主名字直接引用任意已注册组件：
//! `add_component / get_component / set_component / remove_component /
//! component_get / component_set / component_field` + `Physics`（重力/速度/跳跃）。
//!
//! 宿主用 `support/contract_host.rs`（引擎 `runtime_api.rs` 契约的测试替身）。
//!
//! 运行：`cargo test -p becf-script --test g_script_components_becf`

#[path = "support/contract_host.rs"]
mod contract_host;

use becf_script::compiler::compile_named;
use becf_script::{Host, Program, Vm};
use contract_host::ContractHost;

const DEMO: &str = include_str!("../../../projects/script_comp/scripts/jump.becf");

fn compile(src: &str, file: &str) -> Program {
    compile_named(src, file).unwrap_or_else(|es| {
        panic!(
            "{file} 必须可编译:\n{}",
            es.iter().map(|e| e.to_string()).collect::<Vec<_>>().join("\n")
        )
    })
}

/// 跑一个 BECF 事件；返回宿主（断言用）。
fn run_event(src: &str, file: &str, event: &str, host: &mut ContractHost) -> Option<becf_script::Value> {
    run_event_args(src, file, event, &[becf_script::Value::Num(0.016)], host)
}

fn run_event_args(
    src: &str,
    file: &str,
    event: &str,
    args: &[becf_script::Value],
    host: &mut ContractHost,
) -> Option<becf_script::Value> {
    let prog = compile(src, file);
    let mut vm = Vm::new(&prog);
    vm.run_init(&prog, host).expect("init 失败");
    vm.call_event(&prog, event, args, host)
        .unwrap_or_else(|e| panic!("{file}:{event} 执行失败：{e}"))
}

#[test]
fn becf_add_get_set_remove_roundtrip() {
    let mut h = ContractHost::new();
    h.spawn(1, &["Mesh"]);

    let src = r#"
        on start(dt) {
            var rb = add_component(1, "Rigidbody");
            log("rb_index", rb);
            set_component(1, "Rigidbody", rb, "useGravity", true);
            log("useGravity", get_component(1, "Rigidbody", rb, "useGravity"));
            set_component(1, "Rigidbody", rb, "mass", 3.5);
            log("mass", get_component(1, "Rigidbody", rb, "mass"));
            var box = add_component(1, "BoxCollider");
            set_component(1, "BoxCollider", box, "size", [2, 1, 4]);
            log("size", get_component(1, "BoxCollider", box, "size"));
            remove_component(1, "BoxCollider", box);
            log("after_remove", get_component(1, "BoxCollider", 0, "size"));
        }
    "#;
    run_event(src, "roundtrip.becf", "start", &mut h);

    assert_eq!(h.count(1, "Rigidbody"), 1);
    assert!(h.flag(1, "Rigidbody", 0, "useGravity"), "useGravity 必须写成 true");
    assert_eq!(h.num(1, "Rigidbody", 0, "mass"), 3.5);
    assert_eq!(h.count(1, "BoxCollider"), 0, "remove_component 必须真删");
    assert!(h.lines.iter().any(|l| l.starts_with("rb_index 0")));
    assert!(
        h.lines.iter().any(|l| l.contains("useGravity true")),
        "日志应看到 useGravity true，实际：{:?}",
        h.lines
    );
}

#[test]
fn becf_unique_component_add_twice_returns_existing_index() {
    let mut h = ContractHost::new();
    h.spawn(2, &["Mesh"]);
    let src = r#"
        on start(dt) {
            var a = add_component(2, "Rigidbody");
            var b = add_component(2, "Rigidbody");
            log("a", a, "b", b);
        }
    "#;
    run_event(src, "unique.becf", "start", &mut h);
    assert_eq!(h.count(2, "Rigidbody"), 1, "唯一组件不得产生第二个实例");
    assert!(h.lines[0].starts_with("a 0 b 0"), "两次都返回 0，实际 {:?}", h.lines);
}

#[test]
fn becf_unknown_kind_is_safe_minus_one() {
    let mut h = ContractHost::new();
    h.spawn(3, &["Mesh"]);
    let src = r#"
        on start(dt) {
            var r = add_component(3, "NotAComponent");
            log("ret", r);
            if (r < 0) {
                log("handled");
            }
        }
    "#;
    run_event(src, "unknown.becf", "start", &mut h);
    assert_eq!(h.count(3, "NotAComponent"), 0);
    assert!(h.lines.iter().any(|l| l == "ret -1"));
    assert!(h.lines.iter().any(|l| l == "handled"), "脚本必须能安全处理未知类型");
    assert!(h.errors.iter().any(|e| e.starts_with("unknown_kind:NotAComponent")));
}

#[test]
fn becf_physics_gravity_jump_velocity() {
    let mut h = ContractHost::new();
    h.spawn(4, &["Mesh", "Rigidbody", "Collider"]);
    h.grounded.insert(4, true);
    let src = r#"
        on start(dt) {
            set_gravity(0, -20, 0);
            log("g", get_gravity());
            var jumped = try_jump(4, 7.5);
            log("jumped", jumped);
            log("vy", rigidbody_velocity(4));
            set_rigidbody_velocity(4, 1, 2, 3);
            log("v2", rigidbody_velocity(4));
            log("grounded", is_grounded(4));
        }
    "#;
    run_event(src, "phys.becf", "start", &mut h);
    assert_eq!(h.gravity, [0.0, -20.0, 0.0]);
    assert_eq!(h.velocity[&4], [1.0, 2.0, 3.0]);
    assert!(!h.grounded[&4]);
}

fn dump(h: &ContractHost) {
    // `--nocapture` 时把宿主日志原样打出来，作为“命令 + 日志”证据。
    for line in &h.lines {
        println!("[becf] {line}");
    }
    for e in &h.errors {
        println!("[error] {e}");
    }
}

#[test]
fn becf_demo_script_adds_rigidbody_and_collider_with_gravity() {
    let mut h = ContractHost::new();
    // 演示语义：模型初始只有 Mesh，脚本在 start 里补 Rigidbody + BoxCollider。
    h.spawn(1, &["Mesh"]);
    run_event(DEMO, "projects/script_comp/scripts/jump.becf", "start", &mut h);
    dump(&h);

    assert_eq!(h.count(1, "Rigidbody"), 1, "start 应自动加 Rigidbody");
    assert_eq!(h.count(1, "BoxCollider"), 1, "start 应自动加 BoxCollider");
    assert!(h.flag(1, "Rigidbody", 0, "useGravity"), "useGravity=true");

    // 跳跃：落地后按跳跃键 → velocity.y 被设成正数（KeyS = 空格键的宿主键名）。
    h.grounded.insert(1, true);
    run_event_args(
        DEMO,
        "projects/script_comp/scripts/jump.becf",
        "key",
        &[becf_script::Value::Str("Space".into())],
        &mut h,
    );
    let vy = h.velocity.get(&1).map(|v| v[1]).unwrap_or(0.0);
    assert!(vy > 0.0, "跳跃应把 velocity.y 设成正数，实际 {vy}");
    assert!(
        h.lines.iter().any(|l| l.contains("jump")),
        "演示脚本应打日志，实际 {:?}",
        h.lines
    );
}
