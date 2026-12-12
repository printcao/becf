//! B 线第 12 轮：按钮按压回调动效的纯模型断言。

use becf_engine::ui::PressAnim;

#[test]
fn press_compresses_and_eases_back() {
    let mut anim = PressAnim::new();
    assert_eq!(anim.scale_at(0), 1.0);

    anim.press(10);
    // 前两帧保持压缩。
    assert_eq!(anim.scale_at(10), 0.96);
    assert_eq!(anim.scale_at(11), 0.96);

    // 回弹区间单调不减，8 帧后回到 1.0。
    let mut prev = 0.96_f32;
    for frame in 12..=17 {
        let s = anim.scale_at(frame);
        assert!(s >= prev - 1e-6, "回弹不应倒退：frame={frame} {s} < {prev}");
        prev = s;
    }
    assert_eq!(anim.scale_at(18), 1.0);
}

#[test]
fn reset_clears_press() {
    let mut anim = PressAnim::new();
    anim.press(3);
    anim.reset();
    assert_eq!(anim.scale_at(3), 1.0);
}
