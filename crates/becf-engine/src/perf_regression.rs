//! 计数型性能回归：锁定「编辑器 idle 每帧成本不累积」这一类退化。
//!
//! 背景：2D 编辑器曾出现 frame=1 后恒定 ~2.5fps。排查结论是：
//! - `UiBatch` 只存统计、不持有 quad 列表；`sync_frame` 每帧重置 `quads/glyphs`；
//! - `framebuffer.ui_quads` 在 `begin()` 每帧 `clear()`；
//! - `TextAtlas` 的 key 是 `(char, px 量化到 1/4)`，不含帧号/未量化浮点，
//!   稳态后 cells/baked 不增长。
//!
//! 本模块用**计数断言**（cells/baked/quad 数、每帧缓存未命中数）为主，
//! 时间只做「末段中位耗时 ≤ 首帧 3 倍」的**相对**断言（不写绝对 ms 阈值，
//! 避免不同机器负载抖动）。无系统字体的最小 CI 环境直接 skip，不假装通过。

use std::time::Instant;

use becf_core::text::FontSet;
use becf_gpu::text_atlas::TextAtlas;
use becf_gpu::ui_batch::UiBatch;

/// 模拟编辑器稳态：固定字符集 + 固定字号集合，连续跑 `N` 帧。
///
/// 每帧都走一遍 `TextAtlas::glyph`（命中缓存）与 `UiBatch::sync_frame`
/// （统计重置），并在 sync 前灌入上一帧的 quad 计数，验证它不会跨帧累积。
#[test]
fn steady_state_frames_do_not_accumulate_cells_or_quads() {
    let mut font = FontSet::load_system();
    if !font.is_ok() {
        eprintln!("skip: 无可用系统字体，跳过图集累积回归");
        return;
    }

    const N: usize = 300;
    const WARM: usize = 30;
    // 固定文本：字符与字号都不随帧变化（真实编辑器 idle 时文本集合稳定）。
    let chars: Vec<char> = "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz"
        .chars()
        .collect();
    let sizes = [12.0_f32, 13.5, 14.0, 16.0, 18.0, 20.0, 24.0];

    let mut atlas = TextAtlas::new();
    let mut batch = UiBatch::new();

    let mut first_frame_ns: Option<u128> = None;
    let mut warm_ns: Vec<u128> = Vec::new();
    let mut last_ns: Vec<u128> = Vec::new();

    let mut cells_warm = 0usize;
    let mut baked_warm = 0u64;
    let mut misses_warm = 0u64;

    for f in 0..N {
        // 模拟一帧开始：上一帧文本绘制产生了 quad/glyph 统计。
        batch.quads = 12_345;
        batch.glyphs = 6_789;

        let t0 = Instant::now();
        let mut frame_misses = 0u64;
        for (i, ch) in chars.iter().enumerate() {
            let px = sizes[i % sizes.len()];
            let before = atlas.baked();
            let _cell = atlas.glyph(&mut font, *ch, px);
            if atlas.baked() > before {
                frame_misses += 1;
            }
        }
        // 帧末：UiBatch 换帧重置统计（真实路径在 app.rs 帧首 sync_frame，
        // frame_seq 从 1 起单调递增；这里用 f+1 避免与初始 frame=0 撞号）。
        batch.sync_frame((f + 1) as u64);
        let elapsed = t0.elapsed().as_nanos();

        if f == 0 {
            first_frame_ns = Some(elapsed);
        }
        if f >= WARM && f < WARM + 20 {
            warm_ns.push(elapsed);
        }
        if f >= N - 20 {
            last_ns.push(elapsed);
        }
        if f == WARM {
            cells_warm = atlas.cells_len();
            baked_warm = atlas.baked();
            misses_warm = frame_misses;
        }
        // 每帧 sync 后统计必须归零（quad 不跨帧累积）。
        assert_eq!(batch.quads, 0, "frame {f}: quads 未在 sync_frame 重置");
        assert_eq!(batch.glyphs, 0, "frame {f}: glyphs 未在 sync_frame 重置");
    }

    // 1) 图集 cells / 烘焙数在暖机后不得增长（无帧号/浮点 key 导致的重复插字形）。
    assert_eq!(
        atlas.cells_len(),
        cells_warm,
        "TextAtlas cells 在暖机后继续增长：key 可能含帧号或未量化字号"
    );
    assert_eq!(
        atlas.baked(),
        baked_warm,
        "TextAtlas baked 在暖机后继续增长：每帧重复烘焙字形"
    );

    // 2) 暖机后每帧缓存未命中数必须为 0（稳态不应再有新字形）。
    assert_eq!(
        misses_warm, 0,
        "暖机帧仍有字形烘焙，说明字号/字符 key 不稳定"
    );

    // 3) 相对耗时回归：末段中位耗时不得超过首帧的 3 倍。
    //    首帧含字形烘焙，通常更慢；这里只抓「随帧数线性变慢」的退化。
    let first = first_frame_ns.expect("至少跑了一帧");
    let mut last = last_ns;
    last.sort_unstable();
    let last_med = last[last.len() / 2];
    assert!(
        last_med <= first.saturating_mul(3),
        "末段中位耗时 {last_med}ns 超过首帧 {first}ns 的 3 倍（疑似每帧累积成本）"
    );

    // 4) 暖机段 vs 末段中位：两者应同量级（不允许稳态后继续退化）。
    let mut warm = warm_ns;
    warm.sort_unstable();
    let warm_med = warm[warm.len() / 2];
    assert!(
        last_med <= warm_med.saturating_mul(3),
        "末段中位 {last_med}ns 超过暖机段 {warm_med}ns 的 3 倍（随帧数退化）"
    );
}

/// 浮点字号在同一 1/4 量化桶内必须命中同一缓存 key，防止「字号带微小浮点抖动」
/// 导致每帧重新插字形、整张图集重建上传。
#[test]
fn quantized_px_absorbs_small_float_jitter() {
    let mut font = FontSet::load_system();
    if !font.is_ok() {
        return;
    }
    let mut atlas = TextAtlas::new();
    let base = 16.0_f32;
    let variants = [16.0_f32, 16.0001, 15.9999, 16.00005];
    for px in variants {
        let _ = atlas.glyph(&mut font, 'A', px);
    }
    // 同一量化桶只应烘焙一个字形。
    assert_eq!(atlas.baked(), 1, "同桶浮点字号被当成不同 key 重复烘焙");
    assert_eq!(atlas.cells_len(), 1, "同桶浮点字号产生了多个 cells");
}
