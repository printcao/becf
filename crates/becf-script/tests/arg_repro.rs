//! 回归：非空字典/数组与 nil 比较必须为 false（曾因数值回退误判为 true，
//! 导致 `if (o == nil) o = {}` 清空已传入的参数字典）。
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use becf_script::{compile, Host, Value, Vm};

struct H;
impl Host for H {
    fn call(&mut self, _n: &str, _a: &[Value]) -> Value {
        Value::Nil
    }
}

fn compile_or_panic(src: &str) -> becf_script::Program {
    match compile(src) {
        Ok(p) => p,
        Err(e) => panic!(
            "{}",
            e.iter()
                .map(|x| x.to_string())
                .collect::<Vec<_>>()
                .join("\n")
        ),
    }
}

#[test]
fn dict_and_array_not_equal_nil() {
    let src = r#"
fn f(o, a) {
  var reset = false
  if (o == nil) { reset = true }
  var arr_reset = false
  if (a == nil) { arr_reset = true }
  return { obox: o.box, reset: reset, arr_reset: arr_reset, keys: keys(o) }
}
"#;
    let prog = compile_or_panic(src);
    let mut vm = Vm::new(&prog);
    let mut h = H;
    vm.run_init(&prog, &mut h).unwrap();

    let mut map = HashMap::new();
    map.insert("box".to_string(), Value::Bool(true));
    let o = Value::Map(Rc::new(RefCell::new(map)));
    let a = Value::Arr(Rc::new(RefCell::new(vec![Value::Num(1.0)])));

    let r = vm
        .call_function(&prog, "f", &[o, a], &mut h)
        .unwrap()
        .unwrap();
    let Value::Map(m) = r else { panic!("not map: {r:?}") };
    let m = m.borrow();
    let is_true = |k: &str| {
        m.get(k)
            .map_or(false, |v| v.eq_value(&Value::Bool(true)))
    };
    assert!(is_true("obox"), "obox should be true");
    assert!(is_true("reset") == false, "reset must be false for non-nil map");
    assert!(
        is_true("arr_reset") == false,
        "arr_reset must be false for non-nil array"
    );
}
