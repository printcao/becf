//! BECF v0.2 语言层集成测试：数组/字典/字段/for/break-continue/字符串/
//! 一等函数/私有语句/错误行列/除零/引用语义。
//!
//! 运行：`cargo test -p becf-script --test v02`

use becf_script::{compile, Host, Value, Vm};

#[derive(Default)]
struct RecHost {
    calls: Vec<String>,
    stmts: Vec<String>,
}

impl Host for RecHost {
    fn call(&mut self, name: &str, _args: &[Value]) -> Value {
        self.calls.push(name.to_string());
        Value::Num(1.0)
    }

    fn statement(&mut self, name: &str, _args: &[Value]) -> Value {
        self.stmts.push(name.to_string());
        Value::Num(1.0)
    }
}

fn compile_ok(src: &str) -> becf_script::Program {
    compile(src).unwrap_or_else(|es| panic!("编译失败: {}", es.iter().map(|e| e.to_string()).collect::<Vec<_>>().join("\n")))
}

fn compile_ok_hosts(src: &str, hosts: &[&str]) -> becf_script::Program {
    becf_script::compile_with_hosts(src, hosts)
        .unwrap_or_else(|es| panic!("编译失败: {}", es.iter().map(|e| e.to_string()).collect::<Vec<_>>().join("\n")))
}

fn run_main(src: &str) -> Result<Value, String> {
    let prog = compile_ok(src);
    let mut vm = Vm::new(&prog);
    let mut host = RecHost::default();
    vm.run_init(&prog, &mut host).map_err(|e| e.to_string())?;
    vm.call_function(&prog, "main", &[], &mut host)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "main 未返回值".to_string())
}

fn num(src: &str) -> f64 {
    run_main(src).unwrap().num()
}

#[test]
fn array_literal_index_len_push_pop() {
    let v = run_main(
        r#"
        fn main() {
            var a = [10, 20, 30];
            var n = len(a);
            push(a, 40);
            var last = pop(a);
            return a[0] + a[1] + a[2] + last + n;
        }
        "#,
    )
    .unwrap();
    // 10+20+30+40(pop 返回 40)+3(len) = 103
    assert_eq!(v.num(), 103.0);
}

#[test]
fn array_reference_semantics() {
    // 数组是引用：b=a 后 push，b 也能看到。
    assert_eq!(
        num(
            r#"
            fn main() {
                var a = [1];
                var b = a;
                push(a, 2);
                return len(b);
            }
            "#
        ),
        2.0
    );
}

#[test]
fn dict_literal_field_and_index() {
    assert_eq!(
        num(
            r#"
            fn main() {
                var d = {"hp": 10, "name": "hero"};
                d.mp = 3;
                d["hp"] = 12;
                return d.hp + d.mp;
            }
            "#
        ),
        15.0
    );
}

#[test]
fn dict_has_keys() {
    let v = run_main(
        r#"
        fn main() {
            var d = {"a": 1, "b": 2};
            var k = keys(d);
            return has(d, "a") + has(d, "z") + len(k);
        }
        "#,
    )
    .unwrap();
    // true=1 + false=0 + 2 keys
    assert_eq!(v.num(), 3.0);
}

#[test]
fn c_style_for_sum() {
    assert_eq!(
        num(
            r#"
            fn main() {
                var s = 0;
                for (var i = 1; i <= 10; i = i + 1) {
                    s = s + i;
                }
                return s;
            }
            "#
        ),
        55.0
    );
}

#[test]
fn for_in_over_array() {
    assert_eq!(
        num(
            r#"
            fn main() {
                var arr = [2, 4, 6];
                var s = 0;
                for x in arr {
                    s = s + x;
                }
                return s;
            }
            "#
        ),
        12.0
    );
}

#[test]
fn break_and_continue() {
    assert_eq!(
        num(
            r#"
            fn main() {
                var s = 0;
                for (var i = 0; i < 100; i = i + 1) {
                    if (i == 5) { break; }
                    if (i == 2) { continue; }
                    s = s + i;
                }
                return s;
            }
            "#
        ),
        // 0+1+3+4 = 8（跳过 2，到 5 break）
        8.0
    );
}

#[test]
fn string_builtins() {
    assert_eq!(
        num(
            r#"
            fn main() {
                var s = upper("abc");
                var t = format("{}={}", "hp", 10);
                return len(s) + len(t);
            }
            "#
        ),
        // "ABC"=3，"hp=10"=5
        8.0
    );
}

#[test]
fn split_returns_array() {
    let v = run_main(
        r#"
        fn main() {
            var parts = split("a,b,c", ",");
            return len(parts) + len(parts[0]) + len(parts[2]);
        }
        "#,
    )
    .unwrap();
    // 3 段 + "a" 1 + "c" 1 = 5
    assert_eq!(v.num(), 5.0);
}

#[test]
fn recursion_fib() {
    assert_eq!(
        num(
            r#"
            fn fib(n) {
                if (n < 2) { return n; }
                return fib(n - 1) + fib(n - 2);
            }
            fn main() { return fib(10); }
            "#
        ),
        55.0
    );
}

#[test]
fn first_class_host_function_value() {
    // var f = double 取宿主函数值，再 f(21) 间接调用。
    // 引擎需通过 compile_with_hosts 告知已知宿主名（值位置无法靠调用点预扫描）。
    let src = r#"
        fn main() {
            var f = double;
            return f(21);
        }
        "#;
    let prog = compile_ok_hosts(src, &["double"]);
    let mut vm = Vm::new(&prog);
    let mut host = RecHost::default();
    vm.run_init(&prog, &mut host).unwrap();
    let v = vm
        .call_function(&prog, "main", &[], &mut host)
        .unwrap()
        .unwrap();
    assert_eq!(v.num(), 1.0);
    assert!(host.calls.contains(&"double".to_string()));
}

#[test]
fn private_statement_dispatch() {
    let prog = compile_ok(
        r#"
        fn main() {
            set_score 42;
            return 1;
        }
        "#,
    );
    let mut vm = Vm::new(&prog);
    let mut host = RecHost::default();
    vm.run_init(&prog, &mut host).unwrap();
    vm.call_function(&prog, "main", &[], &mut host).unwrap();
    assert!(
        host.stmts.contains(&"set_score".to_string()),
        "私有语句应走 Host::statement，实际 {:?}",
        host.stmts
    );
}

#[test]
fn division_by_zero_is_zero_not_panic() {
    assert_eq!(
        num(
            r#"
            fn main() {
                return 1 / 0;
            }
            "#
        ),
        0.0
    );
}

#[test]
fn parse_error_carries_line_and_col() {
    let errs = compile(
        r#"
        var x = ;
        "#,
    )
    .unwrap_err();
    let msg = errs[0].to_string();
    assert!(msg.contains("第"), "错误应带行列：{msg}");
    assert!(msg.contains("行"), "错误应带行：{msg}");
}

#[test]
fn var_is_function_scoped_hoisted() {
    // 已知限制（见 B-BECF-v0.2.md）：当前 var 提升到函数作用域，
    // 块内重复声明同名变量会复用同一槽位，尚不支持块级遮蔽。
    assert_eq!(
        num(
            r#"
            fn main() {
                var x = 1;
                if (true) {
                    var x = 2;
                    x = x + 10;
                }
                return x;
            }
            "#
        ),
        12.0
    );
}

#[test]
fn for_in_break_early() {
    assert_eq!(
        num(
            r#"
            fn main() {
                var arr = [1, 2, 3, 4, 5];
                var s = 0;
                for x in arr {
                    if (x == 3) { break; }
                    s = s + x;
                }
                return s;
            }
            "#
        ),
        3.0 // 1+2
    );
}
