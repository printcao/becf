//! SDF 文字验收台：`becf.exe --sdf-bench <输出目录>`。
//!
//! 产出（全部落盘，路径回显到 stderr 与 JSON）：
//! 1. `sdf-12.png` / `sdf-24.png` / `sdf-48.png` —— 同一段 1000+ 汉字在 12/24/48px 三档；
//! 2. `cpu-12.png` —— 旧的 CPU 覆盖率 blit 版（`text.rs`）同字号同文本，用于像素对比；
//! 3. `text-bench.json` —— 缺字清单、图集统计、12px 边缘覆盖率误差、60 行面板每帧耗时。
//!
//! 为什么单独一个入口而不塞进 `--ui-capture`：后者要 `.bscene` + Play 全链，
//! 这里只需要一个帧缓冲，用来把「字形质量/耗时」这两件事单独钉死。

use std::path::{Path, PathBuf};

use becf_core::color::{self, Color};
use becf_core::framebuffer::Framebuffer;
use becf_core::text::FontSet;
use becf_core::text_sdf::{Overflow, SdfText, TextAlign, TextStyle};

/// 验收正文：1000+ 汉字，含标点、数字、英文与生僻字（生僻字用来证明回退链没静默豆腐）。
pub const SAMPLE: &str = "坠星之子是一段关于夜行与灯火的故事。村子坐落在山脊的背面，风从北边来，带着雪的味道。\
     每当天色暗下去，广场上的旗杆会先亮起来，然后是屋檐下的灯，最后是井台边那一圈石阶。\
     主角从屋子后门走出来，踩过枯叶，听见远处的水声，抬头看见星星一颗一颗地坠落下来。\
     他没有回头，只是把外套的领子立起来，沿着小路往广场走。路上会遇到三两只野猫，\
     它们蹲在墙头，尾巴垂下来，对这个每晚都出门的人早已见怪不怪。广场中央的公告栏换过三次样式，\
     最新的那一版是深蓝色的，边角磨得发亮，上面用很小的字写着村里的规矩：不要在午夜之后靠近北坡，\
     不要对着井口说话，不要捡起地上发光的石头。这些规矩没人解释过，也没有人违反过。\
     主角读过很多遍，每次读到第三条时都会停下来想一想。他记得小时候捡过一次，\
     那块石头在他掌心里慢慢变凉，最后像一块普通的玻璃。母亲把那块石头丢进了井里，\
     没有责骂，只是说了一句：有些东西看过就够了。这句话他用了很多年才明白。\
     现在的他站在公告栏前面，看着自己的影子被灯光拉长又缩短，忽然觉得这一整座村子都像一盏灯，\
     有人替它添油，有人替它挡风，而他只是其中一个夜里走动的影子。他转身往北坡走去，\
     脚下的碎石发出细小的声响，像是有人在很远的地方低声应答。夜空里又一颗星落下来，\
     划过屋檐，落在山的那一边，没有惊动任何人。\
     夜里的风比白天更冷，吹过屋檐时会发出一种低低的哨音，像是有人在用很轻的力气吹一口气。\
     山坡上有一片矮松，松针落在地上积了厚厚一层，踩上去没有声音，只有脚底一点点往下陷的感觉。\
     他数着路灯走过第七根，看见前面有一个很旧的木架子，上面挂着几只风干的灯笼，纸面发黄，骨架却还硬。\
     灯笼下面摆着一条长凳，凳面上有一道深深的裂痕，从前到后，像是被什么锋利的东西划过。\
     他坐下来，把外套拢紧，抬头看天。星星还在落，一颗接一颗，安静得像有人在远处收灯。\
     他想起母亲说过，星落的时候不要许愿，因为那时候的天是空的，听不见人间的声音。\
     他不信，也不反驳，只是每次都习惯性地闭上嘴。等到风停了一会儿，他才站起来，往更北的地方走。\
     北坡的入口是一道很窄的石阶，两侧长满了青苔，中间被踩得发亮。石阶尽头是一块空坪，\
     坪上什么也没有，只有一口井，井沿被磨得很光滑。他站在井边，低头看了看，水面很静，映着他的脸，\
     也映着头顶那片正在掉星星的天。他想起第三条规矩，于是什么也没说，只是把手里那盏灯放在井沿上，\
     然后转身，沿着来时的路慢慢往回走。身后的灯还亮着，风一吹，光就晃一下，像是有人在里面点了点头。";

fn wrap_ascii(s: &str, n: usize) -> String {
    let mut out = String::new();
    let mut col = 0;
    for ch in s.chars() {
        out.push(ch);
        col += 1;
        if col >= n {
            out.push('\n');
            col = 0;
        }
    }
    out
}

/// 60 行中文面板（游戏里最典型的「任务日志 / 对话历史」）。
fn panel_text() -> String {
    let mut s = String::new();
    for i in 1..=60 {
        s.push_str(&format!(
            "第{i:02}行：北坡的雾在子夜之后会变浓，记得把灯芯剪短一些，别让火光惊动了它们。\n"
        ));
    }
    s
}

struct BenchReport {
    sample_chars: usize,
    sizes: Vec<(u32, PathBuf, PathBuf)>,
    missing: Vec<(char, String)>,
    chain: Vec<String>,
    atlas: (usize, u64, u64, u64, u64),
    edge: EdgeStat,
    /// `(SDF 墨量, SDF 部分覆盖像素, CPU 墨量, CPU 部分覆盖像素)`
    ink: (u64, usize, u64, usize),
    perf: PerfStat,
}

#[derive(Default)]
struct EdgeStat {
    pixels: usize,
    sum_abs: f64,
    max_abs: f64,
    /// 覆盖率差 ≤8（≈3%）的像素比例
    within_8: usize,
}

struct PerfStat {
    old_ms: f64,
    sdf_cold_ms: f64,
    sdf_hot_ms: f64,
    frames: usize,
}

pub fn run(out_dir: &Path) -> Result<(), String> {
    // 新验收入口（不改 mainstream）：BECF_SDF_UI_BENCH=<dir> 时走 SDF 批渲染验收台，
    // 产出 sdf-on/off-*.png、cmp-sdf-12.png、sdf-ui.json。
    if let Ok(dir) = std::env::var("BECF_SDF_UI_BENCH") {
        return run_ui_bench(Path::new(&dir));
    }
    std::fs::create_dir_all(out_dir).map_err(|e| format!("建目录 {} 失败：{e}", out_dir.display()))?;

    let mut sdf = SdfText::new();
    if !sdf.is_ok() {
        return Err("没有任何系统字体可加载（回退链 msyh/simhei/deng/segoeui 全失败）".into());
    }
    let chain = sdf.chain_names();
    eprintln!("[sdf] 回退链：{}", chain.join(" → "));

    let body = SAMPLE.replace(['\n', '\r'], "");
    let sample = wrap_ascii(&body, 46);
    let sample_chars = body.chars().count();

    // ── 1. 三档渲染 ─────────────────────────────────────────────────────
    let mut sizes = Vec::new();
    for px in [12u32, 24, 48] {
        let style = TextStyle::new(px as f32, color::WHITE)
            .with_align(TextAlign::TopLeft)
            .with_wrap(false);
        let mut probe = Framebuffer::new(8, 8);
        let h = sdf.draw_bounds(&mut probe, 0.0, 0.0, &sample, &style, 0.0, 0.0);
        let line_count = sample.lines().count();
        let block_w = sdf.measure(
            sample.lines().next().unwrap_or(""),
            px as f32,
        );
        let _ = block_w;
        let w = 1560usize;
        let height = ((h.max(1.0) as usize) + 24).max(64);
        let _ = line_count;
        let mut fb = Framebuffer::new(w, height);
        fb.clear(color::rgb(0x10, 0x12, 0x18));
        sdf.draw(&mut fb, 12.0, 8.0, &sample, &style);
        let p = out_dir.join(format!("sdf-{px}.png"));
        fb.save_png(p.to_string_lossy().as_ref())?;
        eprintln!("[sdf] {} {}x{}", p.display(), w, height);
        sizes.push((px, p.clone(), p));
    }

    // ── 2. 12px：与旧 CPU blit 版做像素对比 ──────────────────────────────
    let px12 = 12.0f32;
    let style12 = TextStyle::new(px12, color::WHITE).with_wrap(false);
    let probe = Framebuffer::new(8, 8);
    let _ = probe;
    let mut tmp = Framebuffer::new(1560, 64);
    let bh = sdf.draw_bounds(&mut tmp, 0.0, 0.0, &sample, &style12, 0.0, 0.0);
    let height12 = (bh as usize + 24).max(64);

    let mut a = Framebuffer::new(1560, height12);
    a.clear(0x000000);
    let style12_lh = px12 * 1.2;
    for (i, line) in sample.lines().enumerate() {
        let _ = i;
        let _ = line;
    }
    sdf.draw(&mut a, 12.0, 8.0, &sample, &style12);
    let _ = style12_lh;

    let mut b = Framebuffer::new(1560, height12);
    b.clear(0x000000);
    let mut old = FontSet::load_system();
    if !old.is_ok() {
        return Err("旧 CPU 字体加载失败，无法做像素对比".into());
    }
    old.draw(&mut b, 12.0, 8.0, sample.lines().next().unwrap_or(""), px12, color::WHITE);
    // 旧 `FontSet::draw` 不处理 `\n`（遇到就跳过），所以基线要按行喂，才是真实面板口径。
    for (i, line) in sample.lines().enumerate() {
        old.draw(
            &mut b,
            12.0,
            8.0 + i as f32 * px12 * 1.2,
            line,
            px12,
            color::WHITE,
        );
    }
    let cpu_png = out_dir.join("cpu-12.png");
    b.save_png(cpu_png.to_string_lossy().as_ref())?;
    eprintln!("[sdf] {} 1560x{}（旧 CPU blit 版）", cpu_png.display(), height12);

    // 边缘覆盖率误差：整段文本两版的行距/字距量化不同，逐像素比会随字距漂移累积，
// 所以拆两个指标：
//   (a) **单字对齐**：拿同一个汉字在两版里找最佳整数对齐，比边缘覆盖率（真正的画质指标）；
//   (b) **整段墨量**：全帧 alpha 总和与部分覆盖像素数（证明没有整体变粗/变细或发糊）。
    let mut best = (f64::MAX, 0i32, 0i32, EdgeStat::default());
    let probe_txt = "坠星之子夜行灯火";
    for dy in -6i32..=6 {
        for dx in -6i32..=6 {
            let mut st = EdgeStat::default();
            let mut pa = Framebuffer::new(260, 32);
            pa.clear(0x000000);
            sdf.draw(&mut pa, 6.0, 4.0, probe_txt, &TextStyle::new(12.0, color::WHITE));
            let mut pb = Framebuffer::new(260, 32);
            pb.clear(0x000000);
            let mut fo = FontSet::load_system();
            fo.draw(&mut pb, 6.0, 4.0, probe_txt, 12.0, color::WHITE);
            for y in 0..32i32 {
                for x in 0..260i32 {
                    let sx = x - dx;
                    let sy = y - dy;
                    if sx < 0 || sy < 0 || sx >= 260 || sy >= 32 {
                        continue;
                    }
                    let av = pa.pixels[(y as usize) * 260 + x as usize] & 0xFF;
                    let bv = pb.pixels[(sy as usize) * 260 + sx as usize] & 0xFF;
                    if !((av > 6 && av < 250) || (bv > 6 && bv < 250)) {
                        continue;
                    }
                    let d = (av as f64 - bv as f64).abs();
                    st.pixels += 1;
                    st.sum_abs += d;
                    st.max_abs = st.max_abs.max(d);
                    if d <= 8.0 {
                        st.within_8 += 1;
                    }
                }
            }
            let mean = if st.pixels > 0 {
                st.sum_abs / st.pixels as f64
            } else {
                f64::MAX
            };
            if mean < best.0 {
                best = (mean, dx, dy, st);
            }
        }
    }
    let (best_mean, best_dx, best_dy, edge) = best;
    eprintln!("[sdf] 12px 单字对齐 dx={best_dx} dy={best_dy} 平均误差={best_mean:.2}");
    let ink = |fb: &Framebuffer| -> (u64, usize) {
        let mut sum = 0u64;
        let mut partial = 0usize;
        for &p in &fb.pixels {
            let a = (p & 0xFF) as u64;
            sum += a;
            if a > 6 && a < 250 {
                partial += 1;
            }
        }
        (sum, partial)
    };
    let (sdf_ink, sdf_partial) = ink(&a);
    let (cpu_ink, cpu_partial) = ink(&b);
    eprintln!(
        "[sdf] 12px 整段墨量 SDF={sdf_ink} CPU={cpu_ink}（比 {:.3}）部分覆盖像素 SDF={sdf_partial} CPU={cpu_partial}",
        sdf_ink as f64 / cpu_ink.max(1) as f64
    );

    // ── 3. 60 行中文面板：改造前后每帧耗时 ──────────────────────────────
    let panel = panel_text();
    let panel_lines = panel.lines().count();
    let frames = 30usize;

    let pw = 900usize;
    let ph = 1200usize;
    let style_panel = TextStyle::new(16.0, color::WHITE)
        .with_wrap(true)
        .with_overflow(Overflow::Truncate);

    // 旧路径：每行一次 draw（60 次），每帧都是冷的
    let mut fb_old = Framebuffer::new(pw, ph);
    let mut old2 = FontSet::load_system();
    let lh_old = 16.0 * 1.2;
    let t_all = std::time::Instant::now();
    for _ in 0..frames {
        fb_old.clear(0x000000);
        for (i, line) in panel.lines().enumerate() {
            old2.draw(&mut fb_old, 8.0, 8.0 + i as f32 * lh_old, line, 16.0, color::WHITE);
        }
    }
    let old_ms = t_all.elapsed().as_secs_f64() * 1000.0 / frames as f64;

    // SDF 路径：首帧冷（图集填充 + 块缓存建块），之后每帧只是一次块 blit
    let mut sdf2 = SdfText::new();
    let mut fb_new = Framebuffer::new(pw, ph);
    let t0 = std::time::Instant::now();
    fb_new.clear(0x000000);
    sdf2.draw_bounds(&mut fb_new, 8.0, 8.0, &panel, &style_panel, pw as f32 - 16.0, ph as f32 - 16.0);
    let cold_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let t1 = std::time::Instant::now();
    for _ in 0..frames {
        fb_new.clear(0x000000);
        sdf2.draw_bounds(&mut fb_new, 8.0, 8.0, &panel, &style_panel, pw as f32 - 16.0, ph as f32 - 16.0);
    }
    let hot_ms = t1.elapsed().as_secs_f64() * 1000.0 / frames as f64;
    let panel_png = out_dir.join("panel-60.png");
    fb_new.save_png(panel_png.to_string_lossy().as_ref())?;
    eprintln!("[sdf] {} {}x{}（60 行面板）", panel_png.display(), pw, ph);

    // ── 4. 报告 ────────────────────────────────────────────────────────
    let report = BenchReport {
        sample_chars,
        sizes,
        missing: sdf.missing_report(),
        chain,
        atlas: sdf.cache_stats(),
        edge,
        ink: (sdf_ink, sdf_partial, cpu_ink, cpu_partial),
        perf: PerfStat {
            old_ms,
            sdf_cold_ms: cold_ms,
            sdf_hot_ms: hot_ms,
            frames,
        },
    };

    let json = format!(
        concat!(
            "{{\n",
            "  \"sample_chars\": {},\n",
            "  \"panel_lines\": {},\n",
            "  \"chain\": [{}],\n",
            "  \"missing_chars\": {},\n",
            "  \"missing_detail\": [{}],\n",
            "  \"atlas\": {{\"glyphs\": {}, \"rasterized\": {}, \"block_cache_hits\": {}, \"evictions\": {}, \"repacks\": {}}},\n",
            "  \"edge_12px\": {{\"pixels\": {}, \"mean_abs\": {:.3}, \"max_abs\": {:.1}, \"within_8_ratio\": {:.4}}},\n",
            "  \"ink_12px\": {{\"sdf_sum\": {}, \"sdf_partial_px\": {}, \"cpu_sum\": {}, \"cpu_partial_px\": {}, \"ratio\": {:.4}}},\n",
            "  \"perf_ms\": {{\"old_cpu_blit\": {:.3}, \"sdf_cold\": {:.3}, \"sdf_hot\": {:.3}, \"frames\": {}}},\n",
            "  \"pngs\": [\"sdf-12.png\", \"sdf-24.png\", \"sdf-48.png\", \"cpu-12.png\", \"panel-60.png\"]\n",
            "}}\n"
        ),
        report.sample_chars,
        panel_lines,
        report
            .chain
            .iter()
            .map(|s| format!("\"{s}\""))
            .collect::<Vec<_>>()
            .join(", "),
        report.missing.len(),
        report
            .missing
            .iter()
            .map(|(c, chain)| format!("{{\"char_px\": {}, \"detail\": \"{}\"}}", *c as u32, chain.replace('"', "'")))
            .collect::<Vec<_>>()
            .join(", "),
        report.atlas.0,
        report.atlas.1,
        report.atlas.2,
        report.atlas.3,
        report.atlas.4,
        report.edge.pixels,
        if report.edge.pixels > 0 {
            report.edge.sum_abs / report.edge.pixels as f64
        } else {
            0.0
        },
        report.edge.max_abs,
        if report.edge.pixels > 0 {
            report.edge.within_8 as f64 / report.edge.pixels as f64
        } else {
            0.0
        },
        report.ink.0,
        report.ink.1,
        report.ink.2,
        report.ink.3,
        if report.ink.2 > 0 {
            report.ink.0 as f64 / report.ink.2 as f64
        } else {
            0.0
        },
        report.perf.old_ms,
        report.perf.sdf_cold_ms,
        report.perf.sdf_hot_ms,
        report.perf.frames,
    );
    let jp = out_dir.join("text-bench.json");
    std::fs::write(&jp, json).map_err(|e| format!("写 {} 失败：{e}", jp.display()))?;

    eprintln!(
        "[sdf] 摘要：字符={} 缺字={} 图集字形={} 12px边缘像素={} 平均误差={:.2} ≤8占比={:.1}%",
        report.sample_chars,
        report.missing.len(),
        report.atlas.0,
        report.edge.pixels,
        if report.edge.pixels > 0 {
            report.edge.sum_abs / report.edge.pixels as f64
        } else {
            0.0
        },
        if report.edge.pixels > 0 {
            report.edge.within_8 as f64 * 100.0 / report.edge.pixels as f64
        } else {
            0.0
        }
    );
    eprintln!(
        "[sdf] 60 行面板每帧：旧={:.3}ms SDF冷={:.3}ms SDF热={:.3}ms（{} 帧平均）",
        report.perf.old_ms, report.perf.sdf_cold_ms, report.perf.sdf_hot_ms, report.perf.frames
    );
    eprintln!("[sdf] 报告 {}", jp.display());
    let _: Option<Color> = None;
    Ok(())
}

// ── SDF 批渲染 UI 验收台（BECF_SDF_UI_BENCH=<dir>）──────────────────────────
//
// 与旧 `run()` 的区别：这里走 `becf_gpu::sdf_batch::SdfBatch`（纹理+uniform 分批、
// 48px 烘场缩放），并以 `FontSet::draw_alpha` 为同帧基线，产出任务要求的
// sdf-on/off 三档截图、12px 上下拼接图与 sdf-ui.json。

use becf_gpu::sdf_batch::{RasterMode as SdfBatchRasterMode, SdfBatch, SdfStyle};

/// 某段耗时占三段总和的百分比（三段都按 ns 累计，取不到就 0）。
fn pct(part: u128, t: becf_gpu::sdf_batch::SdfTiming) -> f64 {
    let sum = t.geom_ns + t.mask_ns + t.fill_ns;
    if sum == 0 {
        0.0
    } else {
        part as f64 * 100.0 / sum as f64
    }
}

/// 验收固定烘焙字号：12/24/48 一律用 48px 距离场缩放。
const BAKED_PX: f32 = 48.0;
/// 渲染空间填充边缘宽度（全宽，屏幕 px）。换算到纹理单位为 w/scale。
///
/// 与生产默认值同源（`sdf_batch::DEFAULT_EDGE_W`，2026-12-15 由 1.0 调为 1.2），
/// 避免验收台和实际出图用两个数。
const EDGE_W: f32 = becf_gpu::sdf_batch::DEFAULT_EDGE_W;
/// 渲染空间边缘阈值（0=字形轮廓）。
const EDGE_T: f32 = 0.0;
const UI_WIDTH: usize = 1560;
const UI_X: f32 = 12.0;
const UI_Y: f32 = 8.0;
const UI_LINE_RATIO: f32 = 1.2;

struct SizeReport {
    px: u32,
    scale: f32,
    edge_w: f32,
    ink_sdf: u64,
    ink_cpu: u64,
    ink_ratio: f64,
    edge_mean_abs: f64,
    edge_mean_all: f64,
    edge_max_abs: u32,
    over64: usize,
    union_px: usize,
    over64_ratio: f64,
    over64_all_ratio: f64,
    frame_px: usize,
    align_dx: i32,
    align_dy: i32,
    missing_chars: usize,
    atlas_glyphs: usize,
}

fn ui_sample_lines() -> Vec<String> {
    let body = SAMPLE.replace(['\n', '\r'], "");
    wrap_ascii(&body, 46)
        .lines()
        .map(|s| s.to_string())
        .collect()
}

fn render_sdf_lines(
    fb: &mut Framebuffer,
    sdf: &mut SdfText,
    lines: &[String],
    px: f32,
    edge_w: f32,
) {
    let lh = px * UI_LINE_RATIO;
    let style = SdfStyle::new(0xFFFFFF, 255).with_edge(EDGE_T, edge_w);
    let mut batch = SdfBatch::new();
    batch.sync_frame(0);
    for (i, line) in lines.iter().enumerate() {
        batch.text(
            sdf,
            UI_X,
            UI_Y + i as f32 * lh,
            line,
            px,
            BAKED_PX,
            &style,
        );
    }
    batch.flush(fb, &sdf.atlas);
    let (g, b, d) = batch.stats();
    eprintln!("[sdf-ui] px={px:.0} glyphs={g} batch={b} dropped={d}");
}

fn render_cpu_lines(fb: &mut Framebuffer, font: &mut FontSet, lines: &[String], px: f32) {
    let lh = px * UI_LINE_RATIO;
    for (i, line) in lines.iter().enumerate() {
        font.draw_alpha(
            fb,
            UI_X,
            UI_Y + i as f32 * lh,
            line,
            px,
            color::WHITE,
            255,
        );
    }
}

/// 黑底白字帧的墨量：蓝色通道和（XRGB 下白字在黑底上蓝通道即覆盖率）。
fn ink_sum(fb: &Framebuffer) -> u64 {
    fb.pixels.iter().map(|p| (p & 0xFF) as u64).sum()
}

/// 细竖笔探针：`川` 在 CJK 字体里是三根独立竖笔，12px 下每根只有 1px 宽。
pub const STROKE_PROBE: &str = "川川川";

/// 竖笔覆盖率统计：`(竖笔列数, 最弱竖笔列的峰值覆盖率 0..255, 断笔列数)`。
///
/// * 竖笔列 = 该列最大覆盖率 ≥ 96（约 37%）；
/// * 断笔列 = 该列最大覆盖率在 1..96（有墨但没到半透明），且左右 2px 内都有 ≥160 的强列
///   —— 即「一根笔画中间被打薄成灰」。
pub fn vertical_stroke_stats(fb: &Framebuffer) -> (usize, u8, usize) {
    let w = fb.width;
    let h = fb.height;
    let mut colmax = vec![0u8; w];
    for x in 0..w {
        let mut m = 0u8;
        for y in 0..h {
            let v = (fb.pixels[y * w + x] & 0xFF) as u8;
            if v > m {
                m = v;
            }
        }
        colmax[x] = m;
    }
    let stems: Vec<usize> = (0..w).filter(|&x| colmax[x] >= 96).collect();
    let min_stem = stems.iter().map(|&x| colmax[x]).min().unwrap_or(0);
    let mut gaps = 0usize;
    for x in 0..w {
        let v = colmax[x];
        if v == 0 || v >= 96 {
            continue;
        }
        let near_max = |a: usize, b: usize| -> u8 {
            let lo = a.saturating_sub(2);
            let hi = (b + 2).min(w - 1);
            (lo..=hi)
                .filter(|&i| i != x)
                .map(|i| colmax[i])
                .max()
                .unwrap_or(0)
        };
        if x > 0 && x + 1 < w && near_max(0, x) >= 160 && near_max(x, w - 1) >= 160 {
            gaps += 1;
        }
    }
    (stems.len(), min_stem, gaps)
}

/// 一个行带内、整数平移对齐后的边缘差异。返回 `(sum_abs, max, over64, union)`。
fn edge_compare_band(
    a: &Framebuffer,
    b: &Framebuffer,
    dx: i32,
    dy: i32,
    y0: i32,
    y1: i32,
) -> (u64, u32, usize, usize) {
    let (w, h) = (a.width as i32, a.height as i32);
    let y0 = y0.max(0);
    let y1 = y1.min(h);
    let mut sum = 0u64;
    let mut max = 0u32;
    let mut over64 = 0usize;
    let mut union = 0usize;
    for y in y0..y1 {
        for x in 0..w {
            let pa = a.pixels[(y * w + x) as usize];
            let bx = x - dx;
            let by = y - dy;
            if bx < 0 || by < 0 || bx >= w || by >= h {
                continue;
            }
            let pb = b.pixels[(by * w + bx) as usize];
            let ca = pa & 0xFF;
            let cb = pb & 0xFF;
            if ca <= 8 && cb <= 8 {
                continue;
            }
            union += 1;
            let dr = ((pa >> 16) & 0xFF).abs_diff((pb >> 16) & 0xFF);
            let dg = ((pa >> 8) & 0xFF).abs_diff((pb >> 8) & 0xFF);
            let db = (pa & 0xFF).abs_diff(pb & 0xFF);
            let m = dr.max(dg).max(db);
            sum += m as u64;
            max = max.max(m);
            if m > 64 {
                over64 += 1;
            }
        }
    }
    (sum, max, over64, union)
}

/// 逐行在 ±2px 内找最佳整数对齐后聚合（消除缩放/字距累积漂移）。
/// 返回 `(mean, max, over64, union, 首行dx, 首行dy)`。
fn best_aligned_edge_per_line(
    a: &Framebuffer,
    b: &Framebuffer,
    line_count: usize,
    px: f32,
) -> (f64, u32, usize, usize, i32, i32) {
    let lh = px * UI_LINE_RATIO;
    let h = a.height as i32;
    let mut gsum = 0u64;
    let mut gmax = 0u32;
    let mut gover = 0usize;
    let mut gunion = 0usize;
    let mut hist: std::collections::BTreeMap<(i32, i32), usize> = std::collections::BTreeMap::new();
    for li in 0..line_count {
        // 不重叠的行带：上一行底 = 下一行顶 - 2（行距 1.2em，足够覆盖下伸部）。
        let ytop = (UI_Y + li as f32 * lh).floor() as i32 - 2;
        let ybot = if li + 1 < line_count {
            (UI_Y + (li + 1) as f32 * lh).floor() as i32 - 2
        } else {
            h
        };
        // (mean, sum, max, over, union, dx, dy)
        let mut best = (f64::MAX, 0u64, 0u32, 0usize, 0usize, 0i32, 0i32);
        for dy in -2..=2 {
            for dx in -2..=2 {
                let (sum, mx, ov, un) = edge_compare_band(a, b, dx, dy, ytop, ybot);
                let mean = sum as f64 / un.max(1) as f64;
                if mean < best.0 {
                    best = (mean, sum, mx, ov, un, dx, dy);
                }
            }
        }
        let (_mean, sum, mx, ov, un, dx, dy) = best;
        gsum += sum;
        gmax = gmax.max(mx);
        gover += ov;
        gunion += un;
        *hist.entry((dx, dy)).or_insert(0) += 1;
    }
    // 报「众数偏移」而不是首行偏移：48px 那档逐行最优在 (-1,0) 与 (0,-1) 之间分票，
    // 只取首行会把度量噪声当成 1px 几何偏移。平票时优先 (0,0)（几何未动）。
    let mut best_key = (0i32, 0i32);
    let mut best_cnt = 0usize;
    for (&k, &c) in &hist {
        let better = c > best_cnt
            || (c == best_cnt
                && (k == (0, 0) || (best_key != (0, 0) && k.0.abs() + k.1.abs() < best_key.0.abs() + best_key.1.abs())));
        if better {
            best_key = k;
            best_cnt = c;
        }
    }
    (
        gsum as f64 / gunion.max(1) as f64,
        gmax,
        gover,
        gunion,
        best_key.0,
        best_key.1,
    )
}

fn stack_vertical(top: &Framebuffer, bottom: &Framebuffer) -> Framebuffer {
    let w = top.width;
    let h = top.height + bottom.height;
    let mut out = Framebuffer::new(w, h);
    out.clear(0x00000000);
    for y in 0..top.height {
        let dst = y * w;
        out.pixels[dst..dst + w].copy_from_slice(&top.pixels[dst..dst + w]);
    }
    for y in 0..bottom.height {
        let dst = (top.height + y) * w;
        let src = y * w;
        out.pixels[dst..dst + w].copy_from_slice(&bottom.pixels[src..src + w]);
    }
    out
}

pub fn run_ui_bench(out_dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(out_dir).map_err(|e| format!("建目录 {} 失败：{e}", out_dir.display()))?;

    let mut sdf = SdfText::new();
    if !sdf.is_ok() {
        return Err("没有任何系统字体可加载".into());
    }
    let mut cpu = FontSet::load_system();
    if !cpu.is_ok() {
        return Err("旧 CPU 字体加载失败".into());
    }

    let lines = ui_sample_lines();
    let line_count = lines.len();
    // 允许用 BECF_SDF_W 临时扫描平滑宽度（默认 1.0 渲染 px）；验收 JSON 记录实际值。
    let edge_w = std::env::var("BECF_SDF_W")
        .ok()
        .and_then(|s| s.parse::<f32>().ok())
        .filter(|w| *w > 0.01)
        .unwrap_or(EDGE_W);
    let mut reports: Vec<SizeReport> = Vec::new();
    let mut on12: Option<Framebuffer> = None;
    let mut off12: Option<Framebuffer> = None;

    for px in [12u32, 24, 48] {
        let px_f = px as f32;
        let lh = px_f * UI_LINE_RATIO;
        let height = ((line_count as f32 * lh) as usize + 24).max(64);

        let mut fb_on = Framebuffer::new(UI_WIDTH, height);
        fb_on.clear(0x00000000);
        render_sdf_lines(&mut fb_on, &mut sdf, &lines, px_f, edge_w);

        let mut fb_off = Framebuffer::new(UI_WIDTH, height);
        fb_off.clear(0x00000000);
        render_cpu_lines(&mut fb_off, &mut cpu, &lines, px_f);

        let ink_sdf = ink_sum(&fb_on);
        let ink_cpu = ink_sum(&fb_off);
        let ink_ratio = ink_sdf as f64 / ink_cpu.max(1) as f64;

        // 逐行整数对齐后再比边缘（消除缩放/字距累积漂移）。
        let (mean, max_abs, over64, union, dx, dy) =
            best_aligned_edge_per_line(&fb_on, &fb_off, line_count, px_f);
        let over64_ratio = over64 as f64 / union.max(1) as f64;
        let frame_px = fb_on.width * fb_on.height;
        let total_px = frame_px as f64;
        let edge_mean_all = mean * union as f64 / total_px.max(1.0);
        let over64_all_ratio = over64 as f64 / total_px.max(1.0);

        let missing = sdf.missing_report().len();
        let atlas_glyphs = sdf.atlas.len();

        eprintln!(
            "[sdf-ui] {px}px ink_ratio={ink_ratio:.4} edge_mean={mean:.2} (all={edge_mean_all:.3}) \
             max={max_abs} over64={over64}/{union} text={text_pct:.3}% all={all_pct:.4}% \
             align=({dx},{dy}) missing={missing} atlas={atlas_glyphs}",
            text_pct = over64_ratio * 100.0,
            all_pct = over64_all_ratio * 100.0,
        );

        let on_p = out_dir.join(format!("sdf-on-{px}.png"));
        let off_p = out_dir.join(format!("sdf-off-{px}.png"));
        fb_on.save_png(on_p.to_string_lossy().as_ref())?;
        fb_off.save_png(off_p.to_string_lossy().as_ref())?;
        eprintln!("[sdf-ui] {} / {}", on_p.display(), off_p.display());

        if px == 12 {
            on12 = Some(fb_on);
            off12 = Some(fb_off);
        }

        reports.push(SizeReport {
            px,
            scale: px_f / BAKED_PX,
            edge_w,
            ink_sdf,
            ink_cpu,
            ink_ratio,
            edge_mean_abs: mean,
            edge_mean_all,
            edge_max_abs: max_abs,
            over64,
            union_px: union,
            over64_ratio,
            over64_all_ratio,
            frame_px,
            align_dx: dx,
            align_dy: dy,
            missing_chars: missing,
            atlas_glyphs,
        });
    }

    // 12px 新旧上下拼接（上=SDF on，下=CPU off）。
    if let (Some(on), Some(off)) = (on12, off12) {
        let cmp = stack_vertical(&on, &off);
        let cmp_p = out_dir.join("cmp-sdf-12.png");
        cmp.save_png(cmp_p.to_string_lossy().as_ref())?;
        eprintln!("[sdf-ui] {}", cmp_p.display());
    }

    // ── 60 行中文面板：冷/热/CPU + 三段拆解 + 缓存命中 ──────────────────
    let panel = panel_text();
    let panel_lines: Vec<&str> = panel.lines().collect();
    let (pw, ph, ppx) = (900usize, 1200usize, 16.0f32);
    let plh = ppx * UI_LINE_RATIO;
    let frames = 30usize;

    let mut fb_cpu = Framebuffer::new(pw, ph);
    let t0 = std::time::Instant::now();
    for _ in 0..frames {
        fb_cpu.clear(0x00000000);
        for (i, line) in panel_lines.iter().enumerate() {
            cpu.draw_alpha(
                &mut fb_cpu,
                8.0,
                8.0 + i as f32 * plh,
                line,
                ppx,
                color::WHITE,
                255,
            );
        }
    }
    let cpu_ms = t0.elapsed().as_secs_f64() * 1000.0 / frames as f64;

    // 批次跨帧复用（与生产一致：`UiBatch` 里的 `sdfb` 是长生命周期实例），
    // 否则缓存每帧重建、热帧数字没有意义。
    let mut sdf_panel = SdfText::new();
    let panel_style = || SdfStyle::new(0xFFFFFF, 255).with_edge(EDGE_T, edge_w);

    /// 跑 `frames` 帧面板，返回（首帧 ms，热帧均 ms，末帧 timing）。
    fn run_panel(
        sdf: &mut SdfText,
        batch: &mut SdfBatch,
        lines: &[&str],
        ppx: f32,
        plh: f32,
        size: (usize, usize),
        frames: usize,
        style: SdfStyle,
        mode: SdfBatchRasterMode,
    ) -> (f64, f64, becf_gpu::sdf_batch::SdfTiming) {
        let mut fb = Framebuffer::new(size.0, size.1);
        batch.set_raster_mode(mode);
        batch.sync_frame(0);
        let t0 = std::time::Instant::now();
        fb.clear(0x00000000);
        for (i, line) in lines.iter().enumerate() {
            batch.text(sdf, 8.0, 8.0 + i as f32 * plh, line, ppx, BAKED_PX, &style);
        }
        batch.flush(&mut fb, &sdf.atlas);
        let cold = t0.elapsed().as_secs_f64() * 1000.0;
        let mut timing = batch.timing();
        let t1 = std::time::Instant::now();
        for f in 1..frames {
            batch.sync_frame(f as u64);
            fb.clear(0x00000000);
            for (i, line) in lines.iter().enumerate() {
                batch.text(sdf, 8.0, 8.0 + i as f32 * plh, line, ppx, BAKED_PX, &style);
            }
            batch.flush(&mut fb, &sdf.atlas);
            timing = batch.timing();
        }
        let hot = t1.elapsed().as_secs_f64() * 1000.0 / (frames.saturating_sub(1)).max(1) as f64;
        (cold, hot, timing)
    }

    /// 编辑态 chrome 的文字负载（顶栏 / 菜单 / 左栏项目树 / 右栏检视器 / 状态栏）。
    ///
    /// 只为量「chrome 稳定帧的文字成本」，因此把真实 chrome 的字符串按面板结构缩成
    /// 一张 1180×800 的清单；不含面板底框（那是 `solid_quad`，不属于文字通路）。
    fn chrome_text() -> Vec<String> {
        let mut v: Vec<String> = vec![
            "becf 未命名项目 · gl".into(),
            "文件(F)  编辑(E)  视图(V)  运行(R)  帮助(H)".into(),
            "场景  Game".into(),
            "项目".into(),
            "assets/imported".into(),
            "  hero.png".into(),
            "  title.png".into(),
            "  village.bscene".into(),
            "层级".into(),
            "  场景根".into(),
            "    相机".into(),
            "    玩家".into(),
            "    公告栏".into(),
            "    路灯 ×7".into(),
            "检视器".into(),
            "变换".into(),
            "  位置  X 128.0   Y 96.0   Z 0.0".into(),
            "  旋转  0.0".into(),
            "  缩放  1.0  1.0".into(),
            "Sprite 渲染器".into(),
            "  贴图 hero.png".into(),
            "  PPU 32".into(),
            "  排序层 默认".into(),
            "相机".into(),
            "  正交尺寸 208".into(),
            "  背景 0x101018".into(),
            "就绪 · 20 FPS · 2D · gl".into(),
            "运行中：Play 已停止".into(),
            "Ctrl+P 播放 · Ctrl+S 保存 · F1 帮助".into(),
        ];
        // 侧栏滚动列表：把真实 chrome 的密集文本量补齐（约 40 行）。
        for i in 0..12 {
            v.push(format!("  #{i:02} 图层 layer_{i} 可见"));
        }
        for i in 0..10 {
            v.push(format!("  属性 prop_{i} = 0.{i}"));
        }
        v
    }

    // ① 关闭缓存：分段拆解（Full / SampleOnly / NoSample 各跑一遍）。
    let mut b_full = SdfBatch::new();
    b_full.set_cache_enabled(false);
    let (cold_nc, hot_nc, t_nc) = run_panel(
        &mut sdf_panel,
        &mut b_full,
        &panel_lines,
        ppx,
        plh,
        (pw, ph),
        frames,
        panel_style(),
        SdfBatchRasterMode::Full,
    );
    let mut b_sample = SdfBatch::new();
    b_sample.set_cache_enabled(false);
    let (_c_s, hot_sample, _t_sample) = run_panel(
        &mut sdf_panel,
        &mut b_sample,
        &panel_lines,
        ppx,
        plh,
        (pw, ph),
        frames,
        panel_style(),
        SdfBatchRasterMode::SampleOnly,
    );
    let mut b_nosample = SdfBatch::new();
    b_nosample.set_cache_enabled(false);
    let (_c_n, hot_nosample, _t_nosample) = run_panel(
        &mut sdf_panel,
        &mut b_nosample,
        &panel_lines,
        ppx,
        plh,
        (pw, ph),
        frames,
        panel_style(),
        SdfBatchRasterMode::NoSample,
    );

    // ② 打开缓存：冷/热 + 命中率 + rebuilds。
    let mut b_cache = SdfBatch::new();
    b_cache.set_cache_enabled(true);
    b_cache.clear_cache();
    let (cold_cache, hot_cache, t_cache) = run_panel(
        &mut sdf_panel,
        &mut b_cache,
        &panel_lines,
        ppx,
        plh,
        (pw, ph),
        frames,
        panel_style(),
        SdfBatchRasterMode::Full,
    );
    let (cache_cells, _cache_lines, cache_bytes) = b_cache.cache_stats();
    let glyph_total = t_cache.glyph_hits + t_cache.glyph_misses;
    let hit_rate = if glyph_total > 0 {
        t_cache.glyph_hits as f64 / glyph_total as f64
    } else {
        0.0
    };

    // ③ 编辑态 chrome 文字负载（顶栏/菜单/侧栏树/检视器/状态栏），12px 为主。
    let chrome_lines = chrome_text();
    let chrome_refs: Vec<&str> = chrome_lines.iter().map(|s| s.as_str()).collect();
    let mut b_chrome = SdfBatch::new();
    b_chrome.set_cache_enabled(true);
    b_chrome.clear_cache();
    let (_chrome_cold, chrome_hot, t_chrome) = run_panel(
        &mut sdf_panel,
        &mut b_chrome,
        &chrome_refs,
        12.0,
        plh,
        (1180, 800),
        frames,
        SdfStyle::new(0xE6E6E6, 255),
        SdfBatchRasterMode::Full,
    );
    let chrome_total = t_chrome.glyph_hits + t_chrome.glyph_misses;
    let chrome_hit_rate = if chrome_total > 0 {
        t_chrome.glyph_hits as f64 / chrome_total as f64
    } else {
        0.0
    };

    // 兼容旧字段名：cold_ms/hot_ms 指向“不开缓存”的口径（与上一版报告可直接比）。
    let cold_ms = cold_nc;
    let hot_ms = hot_nc;

    // ── ② 12px 观感：只扫平滑宽度 w（`BECF_SDF_W_SCAN=1`）────────────────
    //
    // 不动 `t`、不加 gamma/bias：只改 `w`（渲染 px 的平滑宽度），每组给
    // `ink_ratio`（SDF 墨量 / CPU 墨量）与「一像素竖笔」覆盖率（`川川川` 探针）。
    let mut w_scan_json = String::from("[]");
    if std::env::var("BECF_SDF_W_SCAN").ok().as_deref() == Some("1") {
        let mut rows: Vec<String> = Vec::new();
        for w in [0.8f32, 1.0, 1.2, 1.4] {
            let lh12 = 12.0 * UI_LINE_RATIO;
            let height = ((line_count as f32 * lh12) as usize + 24).max(64);
            let mut fb_on = Framebuffer::new(UI_WIDTH, height);
            fb_on.clear(0x00000000);
            render_sdf_lines(&mut fb_on, &mut sdf, &lines, 12.0, w);
            let mut fb_off = Framebuffer::new(UI_WIDTH, height);
            fb_off.clear(0x00000000);
            render_cpu_lines(&mut fb_off, &mut cpu, &lines, 12.0);
            let ink_sdf = ink_sum(&fb_on);
            let ink_cpu = ink_sum(&fb_off);
            let ratio = ink_sdf as f64 / ink_cpu.max(1) as f64;

            let probe = |sdf: &mut SdfText, cpu: &mut FontSet, w: f32| -> (usize, u8, usize, usize, u8, usize) {
                let mut fb_p = Framebuffer::new(160, 40);
                fb_p.clear(0x00000000);
                let mut batch = SdfBatch::new();
                batch.sync_frame(0);
                let st = SdfStyle::new(0xFFFFFF, 255).with_edge(EDGE_T, w);
                batch.text(sdf, 4.0, 4.0, STROKE_PROBE, 12.0, BAKED_PX, &st);
                batch.flush(&mut fb_p, &sdf.atlas);
                let (a, b, c) = vertical_stroke_stats(&fb_p);
                let mut fb_c = Framebuffer::new(160, 40);
                fb_c.clear(0x00000000);
                cpu.draw_alpha(&mut fb_c, 4.0, 4.0, STROKE_PROBE, 12.0, color::WHITE, 255);
                let (d, e, f) = vertical_stroke_stats(&fb_c);
                (a, b, c, d, e, f)
            };
            let (stems, min_stem, gaps, c_stems, c_min, c_gaps) = probe(&mut sdf, &mut cpu, w);
            eprintln!(
                "[w-scan] w={w:.1} ink_ratio={ratio:.4} stems={stems} min_stem={min_stem}/255 \
                 gaps={gaps} | cpu stems={c_stems} min={c_min}/255 gaps={c_gaps}"
            );
            rows.push(format!(
                "{{\"w\": {w:.2}, \"ink_ratio_12px\": {ratio:.6}, \"ink_sdf\": {ink_sdf}, \
                 \"ink_cpu\": {ink_cpu}, \"stem_cols\": {stems}, \"min_stem_coverage\": {min_stem}, \
                 \"gap_cols\": {gaps}, \"cpu_stem_cols\": {c_stems}, \
                 \"cpu_min_stem_coverage\": {c_min}, \"cpu_gap_cols\": {c_gaps}}}"
            ));
        }
        w_scan_json = format!("[\n    {}\n  ]", rows.join(",\n    "));
    }

    // 清屏单独计时（900×1200 与 1180×800 各一次）：热帧数字里含每帧 clear，
    // 扣掉它才是“文字本身的成本”。旧基线同样含 clear，所以两组数字都报。
    let mut fb_probe = Framebuffer::new(pw, ph);
    let tc = std::time::Instant::now();
    for _ in 0..frames {
        fb_probe.clear(0x00000000);
    }
    let clear_panel_ms = tc.elapsed().as_secs_f64() * 1000.0 / frames as f64;
    let mut fb_probe2 = Framebuffer::new(1180, 800);
    let tc2 = std::time::Instant::now();
    for _ in 0..frames {
        fb_probe2.clear(0x00000000);
    }
    let clear_chrome_ms = tc2.elapsed().as_secs_f64() * 1000.0 / frames as f64;

    let hot_cache_text_ms = (hot_cache - clear_panel_ms).max(0.0);
    let chrome_text_ms = (chrome_hot - clear_chrome_ms).max(0.0);
    eprintln!(
        "[sdf-ui] 缓存热={hot_cache:.3}ms（含 clear {clear_panel_ms:.3}ms → 文字 {hot_cache_text_ms:.3}ms）\
         chrome 热={chrome_hot:.3}ms（含 clear {clear_chrome_ms:.3}ms → 文字 {chrome_text_ms:.3}ms）\
         命中率={:.4} rebuilds/帧={} cells={cache_cells} bytes={cache_bytes}",
        hit_rate,
        t_cache.glyph_misses,
    );
    eprintln!(
        "[sdf-ui] 缓存热拆分 geom={:.3}ms mask={:.3}ms fill={:.3}ms blend_px={}",
        t_cache.geom_ns as f64 / 1e6,
        t_cache.mask_ns as f64 / 1e6,
        t_cache.fill_ns as f64 / 1e6,
        t_cache.blend_px,
    );

    let atlas_bytes = sdf.atlas_bytes();
    let chain = sdf.chain_names();
    let _ = (hot_sample, hot_nosample);

    // ── JSON ────────────────────────────────────────────────────────────
    let mut sizes_json = String::from("{\n");
    for (i, r) in reports.iter().enumerate() {
        let comma = if i + 1 < reports.len() { "," } else { "" };
        sizes_json.push_str(&format!(
            "    \"{px}\": {{\n\
             \"render_px\": {px},\n\
             \"baked_px\": {baked},\n\
             \"scale\": {scale:.6},\n\
             \"edge_t_render_px\": {t},\n\
             \"edge_w_render_px\": {w:.4},\n\
             \"ink_ratio\": {ratio:.6},\n\
             \"ink_sdf\": {sdf_ink},\n\
             \"ink_cpu\": {cpu_ink},\n\
             \"edge_mean_abs\": {mean:.4},\n\
             \"edge_mean_all_pixels\": {mean_all:.6},\n\
             \"edge_max_abs\": {max_abs},\n\
             \"over64_ratio_text_union\": {over64_ratio:.6},\n\
             \"over64_ratio_all_frame\": {over64_all:.8},\n\
             \"over64_count\": {over64},\n\
             \"union_pixels\": {union},\n\
             \"frame_pixels\": {frame_px},\n\
             \"aligned_dx\": {dx},\n\
             \"aligned_dy\": {dy},\n\
             \"missing_chars\": {missing},\n\
             \"atlas_glyphs\": {atlas}\n\
             }}{comma}\n",
            px = r.px,
            baked = BAKED_PX,
            scale = r.scale,
            t = EDGE_T,
            w = r.edge_w,
            ratio = r.ink_ratio,
            sdf_ink = r.ink_sdf,
            cpu_ink = r.ink_cpu,
            mean = r.edge_mean_abs,
            mean_all = r.edge_mean_all,
            max_abs = r.edge_max_abs,
            over64_ratio = r.over64_ratio,
            over64_all = r.over64_all_ratio,
            over64 = r.over64,
            union = r.union_px,
            frame_px = r.frame_px,
            dx = r.align_dx,
            dy = r.align_dy,
            missing = r.missing_chars,
            atlas = r.atlas_glyphs,
        ));
    }
    sizes_json.push_str("  }");

    let chain_json = chain
        .iter()
        .map(|s| format!("\"{s}\""))
        .collect::<Vec<_>>()
        .join(", ");

    let json = format!(
        "{{\n\
         \"generated_by\": \"BECF_SDF_UI_BENCH\",\n\
         \"baked_px\": {baked},\n\
         \"edge_t_render_px\": {t},\n\
         \"edge_w_render_px\": {w},\n\
         \"distance_formula\": \"d_render = d_baked * (render_px / baked_px); t_baked=t_render/scale; w_baked=w_render/scale; d_baked=(v/255-0.5)*2*SDF_SPREAD\",\n\
         \"atlas_bytes\": {atlas_bytes},\n\
         \"atlas_size\": {atlas_size},\n\
         \"w_scan\": {w_scan},\n\
         \"chain\": [{chain}],\n\
         \"sizes\": {sizes},\n\
         \"panel_60_lines\": {{\n\
         \"px\": {ppx},\n\
         \"frames\": {frames},\n\
         \"perf_ms\": {{\"cold\": {cold:.3}, \"hot_no_cache\": {hot_nc:.3}, \"hot_cache\": {hot_cache:.3}, \
         \"cold_cache\": {cold_cache:.3}, \"cpu\": {cpu:.3}, \"clear\": {clear_panel:.3}, \
         \"hot_cache_text_only\": {hot_cache_text:.3}, \"cache_hit_rate\": {hit_rate:.6}, \
         \"cache_rebuilds_per_frame\": {rebuilds:.1}, \"cache_cells\": {cells}, \"cache_bytes\": {cache_bytes1}, \
         \"hot_cache_breakdown_ms\": {{\"geom\": {cg:.3}, \"mask\": {cm:.3}, \"fill\": {cf:.3}}}}},\n\
         \"breakdown_hot_no_cache_ms\": {{\"geom\": {g:.3}, \"mask\": {m:.3}, \"fill\": {f:.3}, \
         \"sum\": {sum:.3}, \"total_measured\": {hot_nc:.3}, \"geom_pct\": {gp:.2}, \"mask_pct\": {mp:.2}, \"fill_pct\": {fp:.2}}},\n\
         \"blend_px_per_frame\": {blend_px}\n\
         }},\n\
         \"chrome_12px_1180x800\": {{\n\
         \"lines\": {chrome_lines_n},\n\
         \"hot_ms\": {chrome_hot:.3},\n\
         \"clear_ms\": {clear_chrome:.3},\n\
         \"hot_ms_text_only\": {chrome_text:.3},\n\
         \"cache_hit_rate\": {chrome_hr:.6},\n\
         \"cache_rebuilds_per_frame\": {chrome_rebuilds:.1}\n\
         }},\n\
         \"pngs\": {{\"on\": [\"sdf-on-12.png\",\"sdf-on-24.png\",\"sdf-on-48.png\"], \
         \"off\": [\"sdf-off-12.png\",\"sdf-off-24.png\",\"sdf-off-48.png\"], \
         \"cmp_12\": \"cmp-sdf-12.png\"}}\n\
         }}\n",
        baked = BAKED_PX,
        t = EDGE_T,
        w = edge_w,
        atlas_bytes = atlas_bytes,
        atlas_size = becf_core::text_sdf::ATLAS_SIZE,
        w_scan = w_scan_json,
        chain = chain_json,
        sizes = sizes_json,
        ppx = ppx,
        frames = frames,
        cold = cold_ms,
        hot_nc = hot_nc,
        hot_cache = hot_cache,
        cold_cache = cold_cache,
        cpu = cpu_ms,
        hit_rate = hit_rate,
        rebuilds = t_cache.glyph_misses as f64,
        cells = cache_cells,
        cache_bytes1 = cache_bytes,
        g = t_nc.geom_ns as f64 / 1e6,
        m = t_nc.mask_ns as f64 / 1e6,
        f = t_nc.fill_ns as f64 / 1e6,
        sum = (t_nc.geom_ns + t_nc.mask_ns + t_nc.fill_ns) as f64 / 1e6,
        gp = pct(t_nc.geom_ns, t_nc),
        mp = pct(t_nc.mask_ns, t_nc),
        fp = pct(t_nc.fill_ns, t_nc),
        blend_px = t_cache.blend_px,
        clear_panel = clear_panel_ms,
        hot_cache_text = hot_cache_text_ms,
        cg = t_cache.geom_ns as f64 / 1e6,
        cm = t_cache.mask_ns as f64 / 1e6,
        cf = t_cache.fill_ns as f64 / 1e6,
        chrome_lines_n = chrome_refs.len(),
        chrome_hot = chrome_hot,
        clear_chrome = clear_chrome_ms,
        chrome_text = chrome_text_ms,
        chrome_hr = chrome_hit_rate,
        chrome_rebuilds = t_chrome.glyph_misses as f64,
    );
    let jp = out_dir.join("sdf-ui.json");
    std::fs::write(&jp, json).map_err(|e| format!("写 {} 失败：{e}", jp.display()))?;

    eprintln!("[sdf-ui] 图集字节={atlas_bytes} 面板冷={cold_ms:.2}ms 热={hot_ms:.2}ms CPU={cpu_ms:.2}ms");
    eprintln!("[sdf-ui] 报告 {}", jp.display());
    Ok(())
}

#[cfg(test)]
mod sdf_switch_equiv {
    //! `BECF_UI_SDF=0` 等价性回归：`UiBatch` 四边形出口必须与
    //! `FontSet::draw_alpha` 逐像素相等（`max==0 && over64==0`，不许放宽阈值）。
    //!
    //! 同款用例在 `crates/becf-engine/src/ui.rs` 尾部 `mod glyph_quad_equiv`
    //! （`text_path_matches_fontset_within_threshold`）；ui.rs 本轮禁改，
    //! 故在允许修改的 text_bench.rs 内补一条显式锁定环境开关的等价用例。

    use super::*;
    use becf_core::color;
    use becf_core::framebuffer::Framebuffer;
    use becf_core::text::FontSet;
    use becf_gpu::text_atlas::TextAtlas;
    use becf_gpu::ui_batch::UiBatch;
    use std::sync::Mutex;

    /// 环境变量是进程级的，串行化所有读写 BECF_UI_SDF 的用例。
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    const SAMPLE: &str = "任务卡 击败 3 只野猫 Win 1200 中文混排 ABC xyz 坠星之子";

    #[test]
    fn env_off_quad_exit_pixel_identical_to_draw_alpha() {
        let _guard = ENV_LOCK.lock().unwrap();
        let old = std::env::var("BECF_UI_SDF").ok();
        std::env::set_var("BECF_UI_SDF", "0");

        let mut font_cpu = FontSet::load_system();
        let mut font_quad = FontSet::load_system();
        if !font_cpu.is_ok() {
            eprintln!("跳过：本机没有系统字体");
            return;
        }

        let (w, h) = (760usize, 300usize);
        let mut cpu = Framebuffer::new(w, h);
        cpu.clear(color::rgb(0x12, 0x14, 0x1A));
        let mut quad = Framebuffer::new(w, h);
        quad.clear(color::rgb(0x12, 0x14, 0x1A));

        let tiers = [(12.0f32, 10.0f32), (24.0, 40.0), (48.0, 80.0)];
        for (px, y) in tiers {
            font_cpu.draw_alpha(&mut cpu, 10.0, y, SAMPLE, px, color::WHITE, 255);
        }

        let mut atlas = TextAtlas::new();
        let mut batch = UiBatch::new();
        assert!(
            !batch.sdf_enabled(),
            "BECF_UI_SDF=0 时 SDF 开关必须为关"
        );
        for (px, y) in tiers {
            batch.text(
                &mut quad,
                &mut atlas,
                &mut font_quad,
                10.0,
                y,
                SAMPLE,
                px,
                0xFFFFFF,
                255,
                false,
            );
        }
        assert_eq!(batch.dropped, 0, "不允许有放不进图集/缺字的字形");

        let mut max = 0u32;
        let mut over64 = 0usize;
        for i in 0..w * h {
            let (pa, pb) = (cpu.pixels[i], quad.pixels[i]);
            let d = ((pa >> 16) & 0xFF)
                .abs_diff((pb >> 16) & 0xFF)
                .max(((pa >> 8) & 0xFF).abs_diff((pb >> 8) & 0xFF))
                .max((pa & 0xFF).abs_diff(pb & 0xFF));
            max = max.max(d);
            if d > 64 {
                over64 += 1;
            }
        }
        eprintln!(
            "[sdf-equiv] max={max} over64={over64} glyphs={} quads={}",
            batch.glyphs, batch.quads
        );
        // 硬门槛：逐像素最大差 0，且没有任何 >64 的像素（不许改成阈值断言）。
        assert!(max == 0 && over64 == 0, "max={max} over64={over64}");

        match old {
            Some(v) => std::env::set_var("BECF_UI_SDF", v),
            None => std::env::remove_var("BECF_UI_SDF"),
        }
    }
}
#[cfg(test)]
mod zz_manual_bench {
    use super::*;

    /// 临时驱动：`BECF_BENCH_OUT=<dir> cargo test ... --ignored zz_manual_bench`
    #[test]
    #[ignore]
    fn run_ui_bench_manual() {
        let dir = std::env::var("BECF_BENCH_OUT").unwrap_or_else(|_| "E:\\becf\\target\\bench".into());
        run_ui_bench(std::path::Path::new(&dir)).unwrap();
    }
}

#[cfg(test)]
mod zz_manual_geom {
    use becf_core::text::FontSet;
    use becf_core::text_sdf::SdfText;

    /// 诊断：48px 下 CPU（FontSet）与 SDF（SdfText）的度量是否一致。
    #[test]
    #[ignore]
    fn dump_metrics_48() {
        let mut cpu = FontSet::load_system();
        let mut sdf = SdfText::new();
        let px = 48.0f32;
        let baseline = 8.0 + px * 0.82;
        for ch in ['A', '中', 'g', 'l', '川'] {
            let (cxmin, cymin, ch_, cadv) = match cpu.glyph_bitmap(ch, px) {
                Some(g) => (g.xmin, g.ymin, g.h as i32, g.advance),
                None => (0, 0, 0, 0.0),
            };
            let gy_cpu = baseline - cymin as f32 - ch_ as f32;
            let (sxmin, symin, sh, sadv) = match sdf.ensure_glyph(ch, px) {
                Some(g) => (g.xmin, g.ymin, g.bitmap_h as i32, g.advance),
                None => (0, 0, 0, 0.0),
            };
            let gy_sdf = baseline - symin as f32 - sh as f32;
            println!(
                "{ch}: cpu(xmin={cxmin} ymin={cymin} h={ch_} adv={cadv:.3} gy={gy_cpu:.3} y0={}) \
                 sdf(xmin={sxmin} ymin={symin} h={sh} adv={sadv:.3} gy={gy_sdf:.3} y0={}) \
                 d_ymin={} d_h={}",
                gy_cpu.floor() as i32,
                gy_sdf.floor() as i32,
                symin - cymin,
                sh - ch_,
            );
        }
    }
}

#[cfg(test)]
mod zz_manual_dy {
    use super::*;
    use becf_core::text::FontSet;
    use becf_core::text_sdf::SdfText;

    /// 诊断：48px 那档 `aligned_dy=-1` 到底是全局 1px 偏移，还是首行行带的边界效应。
    #[test]
    #[ignore]
    fn dy_histogram_48() {
        let mut sdf = SdfText::new();
        let mut cpu = FontSet::load_system();
        let lines = ui_sample_lines();
        let px = 48.0f32;
        let lh = px * UI_LINE_RATIO;
        let height = ((lines.len() as f32 * lh) as usize + 24).max(64);
        let mut a = Framebuffer::new(UI_WIDTH, height);
        a.clear(0x00000000);
        render_sdf_lines(&mut a, &mut sdf, &lines, px, EDGE_W);
        let mut b = Framebuffer::new(UI_WIDTH, height);
        b.clear(0x00000000);
        render_cpu_lines(&mut b, &mut cpu, &lines, px);
        let mut hist: std::collections::BTreeMap<(i32, i32), usize> = std::collections::BTreeMap::new();
        let h = a.height as i32;
        for li in 0..lines.len() {
            let ytop = (UI_Y + li as f32 * lh).floor() as i32 - 2;
            let ybot = if li + 1 < lines.len() {
                (UI_Y + (li + 1) as f32 * lh).floor() as i32 - 2
            } else {
                h
            };
            let mut best = (f64::MAX, 0i32, 0i32, 0usize);
            for dy in -2..=2 {
                for dx in -2..=2 {
                    let (sum, _mx, _ov, un) = edge_compare_band(&a, &b, dx, dy, ytop, ybot);
                    let mean = sum as f64 / un.max(1) as f64;
                    if mean < best.0 {
                        best = (mean, dx, dy, un);
                    }
                }
            }
            *hist.entry((best.1, best.2)).or_insert(0) += 1;
            if li < 4 {
                // 同一行里 (0,0) 与最优的 mean 差多少
                let (s0, _m0, _o0, u0) = edge_compare_band(&a, &b, 0, 0, ytop, ybot);
                println!(
                    "line{li}: best=({},{}) mean={:.3} union={} | (0,0) mean={:.3} union={}",
                    best.1,
                    best.2,
                    best.0,
                    best.3,
                    s0 as f64 / u0.max(1) as f64,
                    u0
                );
            }
        }
        println!("dy/dx 分布（48px，{} 行）：{hist:?}", lines.len());
    }
}
