//! 科学计数法负指数回归测试。
//!
//! 原作 JS 的容差常量大量写成 `1e-6` / `1e-9`（`patterns.js:42`、`wards.js:210` 等）。
//! 旧词法器只吃 digits 与 '.'，把这串切成 `Num(1)` `Ident("e")` `Minus` `Num(6)`，
//! 于是在比较表达式里报「期望 ) 但遇到 e」。这里锁住三类行为：
//!   1) 指数带符号可解析，且值等于十进制写法；
//!   2) 大写 `E` 同义；
//!   3) `1e` 这种后面没有数字的不被吞（保持旧行为，避免把标识符 `e` 吃进数字）。

use becf_script::lexer::{lex, Tok};

fn nums(src: &str) -> Vec<f64> {
    lex(src)
        .expect("应能词法通过")
        .into_iter()
        .filter_map(|t| match t.tok {
            Tok::Num(n) => Some(n),
            _ => None,
        })
        .collect()
}

#[test]
fn exponent_negative_in_comparison() {
    // 最小复现：旧版在 1e-6 处报「期望 ) 但遇到 e」
    let toks = lex("var ok = (a < 1e-6);").expect("比较右侧的 1e-6 必须能解析");
    let has_ident_e = toks.iter().any(|t| matches!(&t.tok, Tok::Ident(s) if s == "e"));
    assert!(!has_ident_e, "1e-6 不应被切成数字 1 + 标识符 e");
    let ns = nums("var ok = (a < 1e-6);");
    assert_eq!(ns, vec![1e-6]);
}

#[test]
fn exponent_matches_decimal_literal() {
    assert_eq!(nums("1e-6"), vec![0.000001f64]);
    assert_eq!(nums("1e-4"), vec![0.0001f64]);
    assert_eq!(nums("2.5e-3"), vec![0.0025f64]);
    assert_eq!(nums("1E-9"), vec![1e-9f64]);
    assert_eq!(nums("3e+8"), vec![3e8f64]);
    // 与十进制的位级一致性
    assert_eq!(1e-6f64.to_bits(), 0.000001f64.to_bits());
}

#[test]
fn bare_e_is_not_swallowed() {
    // `1e` 后面不是数字：仍按 Num(1) + Ident("e") 切开（保持旧行为）
    let toks = lex("1e").expect("词法应通过");
    assert!(matches!(toks[0].tok, Tok::Num(_)));
    assert!(matches!(&toks[1].tok, Tok::Ident(s) if s == "e"));
}

#[test]
fn hex_still_works() {
    assert_eq!(nums("0xFF"), vec![255f64]);
    assert_eq!(nums("0x1_0"), vec![16f64]);
}
