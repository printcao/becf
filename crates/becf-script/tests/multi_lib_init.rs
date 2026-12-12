//! 同一程序 import 多个"带顶层语句的库"的回归测试。
//!
//! 缺口背景：编译器把每个脚本/库的顶层语句合成一个同名 `__init`
//! （`compiler.rs` 里 `c.name: "__init"`），而合并第二个库时按函数名查重，
//! 于是报 `dr.b:1: 库函数 __init 与已合并符号重复`。移植 `gameplay/` 时
//! 会大量出现「一个库同时 import dr.combat_hit 与 dr.combat_damage」这种用法，
//! 两个库都有顶层 `export let` 常量表，因此直接卡死。
//!
//! 关键事实：`Program.library_inits` 是**按函数 ID** 顺序执行的（`vm.rs::run_init`），
//! 不依赖名字查找，所以同名完全可以让位给「按库名加后缀」的唯一名。
//!
//! 运行：`cargo test -p becf-script --test multi_lib_init`

use becf_script::library::FileLibraryResolver;
use becf_script::js2becf_shim::JsShimHost;
use becf_script::{compile_with_options, CompileOptions, Value, Vm};
use std::fs;

fn setup(pid_tag: &str, libs: &[(&str, &str)], main_src: &str) -> becf_script::compiler::Program {
    let tmp = std::env::temp_dir().join(format!("becf_multilib_{pid_tag}_{}", std::process::id()));
    let lib_dir = tmp.join("libs");
    fs::create_dir_all(&lib_dir).unwrap();
    for (name, src) in libs {
        fs::write(lib_dir.join(format!("{name}.becf")), src).unwrap();
    }
    let mut resolver = FileLibraryResolver::new(&tmp);
    let mut opts = CompileOptions::new("multi_lib_main.becf");
    opts.resolver = Some(&mut resolver);
    compile_with_options(main_src, opts).expect("跨库编译失败").program
}

#[test]
fn two_libraries_with_top_level_globals_coexist() {
    // 两个库各自有 `export let` 常量（→ 各自一个 `__init`），必须能同时合并
    let prog = setup(
        "two",
        &[
            (
                "dr.a",
                "export let ca = 2\nexport func get_a() { return ca * 10 }\n",
            ),
            (
                "dr.b",
                "export let cb = 70\nexport func get_b() { return cb + 1 }\n",
            ),
        ],
        r#"
from dr.a import get_a
from dr.b import get_b

func run() {
    return [get_a(), get_b()];
}
"#,
    );

    // 两个库的 init 都要登记，且名字去重
    assert_eq!(prog.library_inits.len(), 2, "两个库的顶层初始化都应登记");
    let init_names: Vec<&str> = prog
        .funcs
        .iter()
        .map(|f| f.name.as_str())
        .filter(|n| n.starts_with("__init"))
        .collect();
    assert_eq!(
        init_names.len(),
        2,
        "两个库各一个 __init，实际：{init_names:?}"
    );
    assert!(
        init_names.contains(&"__init@dr.a") && init_names.contains(&"__init@dr.b"),
        "库初始化函数名必须按库名唯一，实际：{init_names:?}"
    );

    // 真跑一遍：两个库的顶层赋值都要生效
    let mut vm = Vm::new(&prog);
    let mut host = JsShimHost::new();
    vm.run_init(&prog, &mut host).expect("init 失败");
    let ret = vm
        .call_function(&prog, "run", &[], &mut host)
        .expect("run 调用失败")
        .expect("无返回值");
    match ret {
        Value::Arr(v) => {
            let v = v.borrow();
            assert_eq!(v[0].num(), 20.0, "dr.a 的顶层常量未初始化");
            assert_eq!(v[1].num(), 71.0, "dr.b 的顶层常量未初始化");
        }
        other => panic!("不是数组: {other:?}"),
    }
}

#[test]
fn library_can_import_two_libraries_each_with_inits() {
    // 真实用法的形状：dr.top 自己再 import dr.a / dr.b，
    // 再由主脚本 import dr.top —— 传递依赖的两份 `__init` 也要能共存
    let prog = setup(
        "chain",
        &[
            ("dr.a", "export let va = 3\nexport func fa() { return va }\n"),
            ("dr.b", "export let vb = 5\nexport func fb() { return vb }\n"),
            (
                "dr.top",
                "import \"dr.a\"\nimport \"dr.b\"\nexport func sum2() { return fa() + fb() }\n",
            ),
        ],
        r#"
from dr.top import sum2

func run() {
    return sum2();
}
"#,
    );

    // dr.a / dr.b 在 dr.top 之前合并
    assert_eq!(prog.library_inits.len(), 2, "两个被依赖库的 init 都要执行");
    let mut vm = Vm::new(&prog);
    let mut host = JsShimHost::new();
    vm.run_init(&prog, &mut host).expect("init 失败");
    let ret = vm
        .call_function(&prog, "run", &[], &mut host)
        .expect("run 调用失败")
        .expect("无返回值");
    assert_eq!(ret.num(), 8.0, "传递依赖的顶层常量未初始化");
}

#[test]
fn duplicate_ordinary_symbol_still_rejected() {
    // 去重只针对 `__init`；真正的重复导出仍必须报错
    let tmp = std::env::temp_dir().join(format!("becf_multilib_dup_{}", std::process::id()));
    let lib_dir = tmp.join("libs");
    fs::create_dir_all(&lib_dir).unwrap();
    fs::write(lib_dir.join("dr.x.becf"), "export func same() { return 1 }\n").unwrap();
    fs::write(lib_dir.join("dr.y.becf"), "export func same() { return 2 }\n").unwrap();
    let mut resolver = FileLibraryResolver::new(&tmp);
    let mut opts = CompileOptions::new("dup_main.becf");
    opts.resolver = Some(&mut resolver);
    let errs = compile_with_options(
        "import \"dr.x\"\nimport \"dr.y\"\nfunc run() { return 0 }\n",
        opts,
    )
    .unwrap_err();
    let all = errs.iter().map(|e| e.msg.clone()).collect::<Vec<_>>().join("\n");
    assert!(
        all.contains("库函数 same 与已合并符号重复"),
        "重复的普通符号必须仍报错，实际：{all}"
    );
}

#[test]
fn identical_body_symbol_from_two_libraries_is_aliased() {
    // 现实场景：dr.flora 与 dr.spells_projectile 各自带一份 core/util.js 的 clamp，
    // 体完全相同。并 12 个库时必须放行（等价于同一实现的别名导出），
    // 且运行期只有一个函数、结果正确。
    let prog = setup(
        "samebody",
        &[
            (
                "dr.flora",
                "export func clamp(x, lo, hi) {\n  if (x < lo) { return lo }\n  if (x > hi) { return hi }\n  return x\n}\nexport func grass_one() { return clamp(5, 0, 1) }\n",
            ),
            (
                "dr.spells_projectile",
                "export func clamp(x, lo, hi) {\n  if (x < lo) { return lo }\n  if (x > hi) { return hi }\n  return x\n}\nexport func proj_one() { return clamp(-3, 0, 1) }\n",
            ),
        ],
        r#"
from dr.flora import grass_one
from dr.spells_projectile import proj_one
from dr.flora import clamp

func run() {
    return [grass_one(), proj_one(), clamp(9, 0, 1)];
}
"#,
    );

    let clamp_defs = prog
        .funcs
        .iter()
        .filter(|f| f.name == "clamp")
        .count();
    assert_eq!(clamp_defs, 1, "同名同实现的 clamp 只应发射一份");

    let mut vm = Vm::new(&prog);
    let mut host = JsShimHost::new();
    vm.run_init(&prog, &mut host).expect("init 失败");
    let ret = vm
        .call_function(&prog, "run", &[], &mut host)
        .expect("run 调用失败")
        .expect("无返回值");
    match ret {
        Value::Arr(v) => {
            let v = v.borrow();
            assert_eq!(v[0].num(), 1.0, "clamp 上界");
            assert_eq!(v[1].num(), 0.0, "clamp 下界");
            assert_eq!(v[2].num(), 1.0, "主脚本直接用 clamp");
        }
        other => panic!("不是数组: {other:?}"),
    }
}
