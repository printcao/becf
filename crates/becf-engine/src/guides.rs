//! 教程注册表：**唯一真源是 `docs/**/*.md`**，本模块只在编译期把它们内嵌进进程。
//!
//! 为什么要内嵌（`include_str!`）而不是运行时读 `docs/`：
//! * 打包产物、拷贝到任意目录的 `becf.exe` 都能看教程，不依赖工作目录；
//! * 文档改了必须重编译才生效 —— 这正是我们要的"单一真源"约束：正文只有仓库里那一份，
//!   代码里**不允许**再抄一遍，否则两份必然漂移。
//!
//! 三条消费路径共用同一份 `GUIDES`：
//! 1. `becf.exe --guide <id>`（命令行，见本模块 `cli`）；
//! 2. `becf.exe --help` 的【教程】区块（`help_block()`）；
//! 3. 编辑器 帮助 → 教程 模态面板（`editor::draw_guide_panel`）。
//!
//! 中文输出注意：Windows 控制台默认 GBK，直接 `println!` 会乱码，调用方需先
//! `ensure_utf8_stdout()`。

/// 一份教程。`body` 是 Markdown 原文（编译期内嵌）。
#[derive(Debug)]
pub struct Guide {
    /// 命令行/面板用的稳定 id（英文小写短横线）。
    pub id: &'static str,
    /// 人类可读标题。
    pub title: &'static str,
    /// 一句话简介（列表用）。
    pub summary: &'static str,
    /// 正文（Markdown 原文，逐字节等于 `docs/...` 里的文件）。
    pub body: &'static str,
}

#[cfg(not(feature = "game-only"))]
pub const GUIDES: &[Guide] = &[
    Guide {
        id: "2d-editor",
        title: "2D 编辑器使用教程",
        summary: "GUI 口径：新建 2D 项目、五格式贴图（png/jpg/jpeg/bmp/tga、魔数优先）、SpriteMask、Tilemap 染色/自动拼接、Camera2D、screen_to_world、触发事件、图集动画、Play 与打包",
        body: include_str!("../../../docs/2d/2D编辑器使用教程-20261214.md"),
    },
    Guide {
        id: "2d-engine",
        title: "2D 引擎开发教程（无头 CLI）",
        summary: "脚本化/CI 口径：无头建场景、建精灵、跑打包与离屏抓帧",
        body: include_str!("../../../docs/2d/2D引擎开发教程.md"),
    },
    Guide {
        id: "2d-api",
        title: "2D 组件与 API 参考",
        summary: "Sprite / SpriteAnimation / SpriteMask / Tilemap / Collider2D / Rigidbody2D（angular_velocity/lock_rotation/ccd）字段契约、screen_to_world 坐标反算与脚本 API",
        body: include_str!("../../../docs/2d/2D组件与API参考.md"),
    },
    Guide {
        id: "script",
        title: "四语言脚本示例（becf/lua/py/cs）",
        summary: "同一份 Sprite 脚本的四种写法：事件名、宿主 API、落盘路径",
        body: include_str!("../../../docs/2d/四语言Sprite示例.md"),
    },
    Guide {
        id: "3d-editor",
        title: "3D 编辑器：Game 视图与退出语义",
        summary: "Scene/Game 两个标签的语义表、render_gate 字段、Play/Esc/Stop 口径",
        body: include_str!("../../../docs/3d/编辑器Game视图与退出语义-20261214.md"),
    },
    Guide {
        id: "pack",
        title: "打包与发布",
        summary: "pack-project.ps1 / becf.exe --build 的参数、产物结构、冒烟与最小暴露策略",
        body: include_str!("../../../docs/port/完成-打包界面-20261213.md"),
    },
    Guide {
        id: "errors",
        title: "常见错误对照表",
        summary: "编译错/运行错/贴图缺失/脚本 file_missing 的红字含义与处理",
        body: include_str!("../../../docs/2d/常见错误对照表-20261214.md"),
    },
    Guide {
        id: "ui-text",
        title: "UI 文字：图集出口 / 光晕 / SDF / 抓帧",
        summary: "文字出口走 UiBatch、几何口径与 1px 坑、BECF_UI_HALO、BECF_UI_SDF=1 的 48px 烘场缩放与实测数字、糊字原因、Scene/Game 抓帧",
        body: include_str!("../../../docs/2d/UI文字与SDF渲染-20261215.md"),
    },

    Guide {
        id: "physics2d",
        title: "2D 物理与碰撞：Collider2D / Rigidbody2D 全链路",
        summary: "六段贯通（能加/能编/能拖/能看/能存/能跑能测）：字段表、body_type 分流、层与掩码、碰撞事件收件箱、raycast2d、自适应子步防穿透、静态与动态-动态 CCD（双方 ccd=true）、编辑器线框与拖手柄、像素↔世界同一投影快照（往返 ≤0.5px）",
        body: include_str!("../../../docs/2d/2D物理与碰撞-20261215.md"),
    },

    // ── 2026-12-16 第二轮文档线新增（id 均不以 `2d-` 开头，避免破坏前缀档测试）──
    Guide {
        id: "3d-tutorial",
        title: "3D 编辑器使用教程（20261216 对齐版）",
        summary: "新建 3D 工程到太阳光/平台/方块阴影/水面/Play/打包；Mesh LOD 滞回选段（交叉淡入未做）、Draco 骨骼解码与 meshopt 显式拒绝、Animator→GPU 蒙皮、相机 yaw/pitch 朝向坑、--pipeline 黑屏已修、无头抓帧",
        body: include_str!("../../../docs/tutorial/3D编辑器使用教程-20261216.md"),
    },
    Guide {
        id: "errors-v2",
        title: "常见错误对照表（20261216 补充版）",
        summary: "五格式贴图与 tex_filter、瓦片碰撞、circle 推出/trigger、动态-动态 CCD、LOD 滞回、stats 覆盖层、相机 yaw/pitch、Draco 骨骼/meshopt、Animator 蒙皮、打包最小暴露与抓帧全黑的现象/根因/修法",
        body: include_str!("../../../docs/tutorial/常见错误对照表-20261216.md"),
    },
    Guide {
        id: "component-fields",
        title: "组件字段参考（2D 与 3D，20261216）",
        summary: "全部组件字段名/默认值/范围的代码核对表：Tilemap tile_tints/autotile、Rigidbody2D angular_velocity/lock_rotation/ccd（含动态-动态）、Mesh lod1/lod2 距离段与 ±10% 滞回（淡入未做）、Animator 姿态发布与 GPU 蒙皮、Camera pitch 符号",
        body: include_str!("../../../docs/tutorial/组件字段参考-2D与3D-20261216.md"),
    },
    Guide {
        id: "gap2d-closeout",
        title: "2D 缺口收口报告（20261216）",
        summary: "SpriteMask 七字段几何裁剪、瓦片碰撞、Camera2D 接线、BMP/TGA 加载、编辑器 Play 触发事件派发、无头真实 aspect 的实测证据与提交",
        body: include_str!("../../../docs/2d/2D缺口收口-20261216.md"),
    },
];

/// 正式包（game-only）：**不内嵌** docs 教程。教程正文是写给开发者的，含「项目中心」
/// 「E:\becf\projects」等开发期字样 —— 内嵌进 mainstream.dll 会让正式包过不了
/// `pack-project.ps1` 的 EDITOR_DLL / MINIMAL_EXPOSURE 门禁，也白白撑大 dll。
/// 保留空表，`--guide` CLI 与 pack.rs 的引用照常编译（无条目）。
#[cfg(feature = "game-only")]
pub const GUIDES: &[Guide] = &[];

/// 按 id 精确查（区分大小写；id 全是小写，调用方多做一次 `to_ascii_lowercase`）。
pub fn find(id: &str) -> Option<&'static Guide> {
    GUIDES.iter().find(|g| g.id == id)
}

/// 一条命中：教程 + 命中强度 + 同强度内的次序分（正文命中次数等）。
#[derive(Clone, Copy, Debug)]
pub struct Hit {
    pub guide: &'static Guide,
    /// 0=id 精确，1=id 前缀，2=id 子串，3=标题/简介子串，4=正文子串，5=子序列模糊。
    /// 数字越小越强；排序时只在**同一档**内比较，跨档不可比（见 [`rank`]）。
    pub tier: u8,
    /// 同档内次序分：越大越靠前（正文命中次数、子序列紧凑度等）。
    pub weight: i32,
}

/// 子序列匹配（`gde` → `2d-editor`）：返回匹配结束位置，用于衡量紧凑度；不命中返回 `None`。
///
/// 只对 ASCII 小写比较，中文按字符跳过（`title`/`summary` 里主要是中文，不参与 `gde` 这类拉丁输入）。
fn subsequence_at(hay: &str, needle: &str) -> Option<usize> {
    let mut it = hay.char_indices();
    let mut last = 0usize;
    for nc in needle.chars() {
        loop {
            let (i, hc) = it.next()?;
            if hc.eq_ignore_ascii_case(&nc) {
                last = i;
                break;
            }
        }
    }
    Some(last)
}

/// 模糊匹配并按强度分档排序：**精确 id 仍优先**，强的档一旦非空就不再往下看。
///
/// 档位顺序（对应 [`Hit::tier`]）：`id 精确 > id 前缀 > id 子串 > 标题/简介子串 > 正文子串 > 子序列`。
/// 这样 `--guide api` 只会命中 `2d-api`（id 子串），不会因为别的正文里出现过 "api" 就变成多命中；
/// 而 `--guide screen` 靠正文子串命中含 `screen_to_world` 的那篇，按出现次数排序。
pub fn rank(query: &str) -> Vec<Hit> {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return Vec::new();
    }
    for tier in 0..=5u8 {
        let mut hits: Vec<Hit> = Vec::new();
        for g in GUIDES {
            let gid = g.id.to_ascii_lowercase();
            let (ok, weight) = match tier {
                0 => (gid == q, 0),
                1 => (gid.starts_with(&q), q.len() as i32),
                2 => (gid.contains(&q), q.len() as i32),
                3 => {
                    let hay = format!("{} {}", g.title, g.summary).to_ascii_lowercase();
                    (hay.contains(&q), q.len() as i32)
                }
                4 => {
                    let n = g.body.to_ascii_lowercase().matches(&q).count();
                    (n > 0, n as i32)
                }
                _ => {
                    let hay = format!("{} {} {}", g.id, g.title, g.summary);
                    match subsequence_at(&hay, &q) {
                        // 越早匹配完越紧凑（结束位置越小分越高）。
                        Some(end) => (true, -(end as i32)),
                        None => (false, 0),
                    }
                }
            };
            if ok {
                hits.push(Hit {
                    guide: g,
                    tier,
                    weight,
                });
            }
        }
        if !hits.is_empty() {
            // 同档：weight 降序；再按 id 升序保证输出稳定（同分不会随注册顺序漂）。
            hits.sort_by(|a, b| {
                b.weight
                    .cmp(&a.weight)
                    .then_with(|| a.guide.id.cmp(b.guide.id))
            });
            return hits;
        }
    }
    Vec::new()
}

/// 列表文本：`id  标题  —— 一句话`，一行一条（`--guide list` 与 `--help` 共用）。
pub fn index_text() -> String {
    let mut out = String::new();
    for g in GUIDES {
        out.push_str(&format!("  {:<10} {}  —— {}\n", g.id, g.title, g.summary));
    }
    out
}

/// `--help` 里的【教程】区块：标题 + `index_text()` + 三条用法。
pub fn help_block() -> String {
    let mut s = String::new();
    s.push_str("【教程】（与编辑器「帮助 → 教程」同一份内容，编译期内嵌，不读 docs 目录）\n");
    s.push_str(&index_text());
    s.push_str("  becf.exe --guide <id>              整篇打印到终端\n");
    s.push_str("  becf.exe --guide list             只列教程清单\n");
    s.push_str("  becf.exe --guide <id> --out <文件>  写成 UTF-8 文件（无 BOM）\n");
    s
}

/// 把 `windows_subsystem = "windows"` 的 launcher 的输出代码页切到 UTF-8。
///
/// Windows 控制台默认 GBK(936)，直接 `println!` 中文会乱码；重定向到文件/管道时走的是
/// Rust 自己的 UTF-8 字节流，**天然无 BOM**，此时不做任何事。
///
/// 判定顺序（都是"探测失败就退一步"，绝不卡住进程）：
/// 1. `GetConsoleMode(STD_OUTPUT_HANDLE)` 成功 → 已经挂着控制台，直接 `SetConsoleOutputCP`；
/// 2. 失败 → `AttachConsole(ATTACH_PARENT_PROCESS)`；成功后再设代码页；
/// 3. 都失败 → 说明 stdout 是文件/管道，保持原样（写出去的就是 UTF-8 字节）。
#[cfg(windows)]
pub fn ensure_utf8_stdout() {
    #[link(name = "kernel32")]
    extern "system" {
        fn AttachConsole(dw_process_id: u32) -> i32;
        fn GetStdHandle(n_std_handle: u32) -> *mut core::ffi::c_void;
        fn GetConsoleMode(h_console_handle: *mut core::ffi::c_void, lp_mode: *mut u32) -> i32;
        fn SetConsoleOutputCP(w_code_page: u32) -> i32;
    }
    const STD_OUTPUT_HANDLE: u32 = 0xFFFF_FFF5; // (DWORD)-11
    const ATTACH_PARENT_PROCESS: u32 = 0xFFFF_FFFF;
    const CP_UTF8: u32 = 65001;
    unsafe {
        let mut mode: u32 = 0;
        let out = GetStdHandle(STD_OUTPUT_HANDLE);
        let mut attached = !out.is_null() && GetConsoleMode(out, &mut mode) != 0;
        if !attached {
            // launcher 是 GUI 子系统进程，从 cmd/pwsh 启动时默认没挂控制台：
            // 挂父进程控制台后再设代码页（重定向到文件时这一步失败，直接跳过）。
            attached = AttachConsole(ATTACH_PARENT_PROCESS) != 0;
        }
        if attached {
            let _ = SetConsoleOutputCP(CP_UTF8);
        }
    }
}

#[cfg(not(windows))]
pub fn ensure_utf8_stdout() {}

/// `becf.exe --guide …` 的命令行实现。
///
/// 返回 `Some(退出码)` 表示本进程就是来打教程的（调用方直接退出）；
/// 没有 `--guide` 时返回 `None`，不干扰打包/关卡/编辑器路径。
pub fn cli(args: &[String]) -> Option<i32> {
    let idx = args.iter().position(|a| a == "--guide")?;
    ensure_utf8_stdout();
    let rest = &args[idx + 1..];
    let mut id: Option<String> = None;
    let mut out: Option<String> = None;
    let mut keyword: Option<String> = None;
    let mut i = 0;
    while i < rest.len() {
        let a = rest[i].as_str();
        if a == "--out" || a == "-o" {
            i += 1;
            out = rest.get(i).cloned();
        } else if !a.starts_with('-') {
            if id.is_none() {
                id = Some(a.to_string());
            } else if keyword.is_none() {
                // `--guide list <关键词>`：第二个裸词是过滤词，不是错误。
                keyword = Some(a.to_string());
            }
        }
        i += 1;
    }
    // `--guide` 后面什么都不给：按 `list` 处理（先看清单再决定，不算错误）。
    let Some(id) = id else {
        print!("{}", help_block());
        return Some(0);
    };
    let id = id.trim().to_ascii_lowercase();
    if id == "list" {
        // `--guide list [关键词]`：有关键词就按同一套分档过滤，无关键词列全部。
        match keyword.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            None => print!("{}", index_text()),
            Some(kw) => {
                let hits = rank(kw);
                if hits.is_empty() {
                    eprintln!("没有匹配 {kw:?} 的教程。全部教程：");
                    eprint!("{}", index_text());
                    return Some(2);
                }
                for h in &hits {
                    print!(
                        "  {:<10} {}  —— {}\n",
                        h.guide.id, h.guide.title, h.guide.summary
                    );
                }
            }
        }
        return Some(0);
    }

    let hits = rank(&id);
    match hits.len() {
        0 => {
            eprintln!("没有匹配 {id:?} 的教程。");
            let cand = suggest(&id);
            if cand.is_empty() {
                eprintln!("可用教程：");
            } else {
                eprintln!("最接近的候选（becf.exe --guide <id>）：");
                for g in cand {
                    eprintln!("  {:<10} {}  —— {}", g.id, g.title, g.summary);
                }
                eprintln!("全部教程：");
            }
            eprint!("{}", index_text());
            Some(2)
        }
        1 => {
            // 唯一命中（含 id 前缀/子串/正文/子序列命中）：直接整篇。
            let g = hits[0].guide;
            if let Some(path) = out {
                // 逐字节写出内嵌正文：与 `docs/**` 里那份文件**完全一致**（含换行符），
                // 这正是"单一真源"的验收口径。
                match std::fs::write(&path, g.body) {
                    Ok(()) => {
                        eprintln!(
                            "[guide] 已写出 {path}（{} 字节，UTF-8 无 BOM，id={}）",
                            g.body.len(),
                            g.id
                        );
                        Some(0)
                    }
                    Err(e) => {
                        eprintln!("[guide] 写文件失败 {path}: {e}");
                        Some(2)
                    }
                }
            } else {
                print!("{}", g.body);
                if !g.body.ends_with('\n') {
                    println!();
                }
                Some(0)
            }
        }
        n => {
            eprintln!("{id:?} 命中 {n} 条教程，请用 id 指定（becf.exe --guide <id>）：");
            for (i, h) in hits.iter().enumerate() {
                eprintln!(
                    "  {}. {:<10} {}  —— {}",
                    i + 1,
                    h.guide.id,
                    h.guide.title,
                    h.guide.summary
                );
            }
            Some(2)
        }
    }
}

/// 未知 id 的候选：按 id/标题的公共前缀与包含关系打分，取最接近的 3 条。
pub fn suggest(id: &str) -> Vec<&'static Guide> {
    let needle = id.to_ascii_lowercase();
    let mut scored: Vec<(i32, &'static Guide)> = GUIDES
        .iter()
        .map(|g| {
            let gid = g.id.to_ascii_lowercase();
            let mut score = 0;
            if gid.starts_with(&needle) || needle.starts_with(&gid) {
                score += 100;
            }
            if gid.contains(&needle) || needle.contains(&gid) {
                score += 50;
            }
            // 公共前缀长度也给分，处理 "2d-edit" 这类半截输入。
            let common = gid
                .chars()
                .zip(needle.chars())
                .take_while(|(a, b)| a == b)
                .count();
            score += common as i32 * 5;
            (score, g)
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0));
    scored
        .into_iter()
        .filter(|(s, _)| *s > 0)
        .take(3)
        .map(|(_, g)| g)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_unique_and_bodies_non_empty() {
        for (i, g) in GUIDES.iter().enumerate() {
            assert!(!g.id.is_empty(), "空 id");
            assert!(!g.title.is_empty(), "{} 空标题", g.id);
            assert!(!g.summary.is_empty(), "{} 空简介", g.id);
            assert!(!g.body.trim().is_empty(), "{} 空正文", g.id);
            for prev in GUIDES.iter().take(i) {
                assert_ne!(prev.id, g.id, "重复 id：{}", g.id);
            }
        }
    }

    #[test]
    fn find_returns_none_for_unknown() {
        assert!(find("2d-editor").is_some());
        assert!(find("no-such-guide").is_none());
        // 大小写不匹配也算未命中（调用方负责归一化）。
        assert!(find("2D-EDITOR").is_none());
    }

    #[test]
    fn suggest_offers_near_matches() {
        let s = suggest("2d-edit");
        assert!(!s.is_empty());
        assert_eq!(s[0].id, "2d-editor");
    }

    #[test]
    fn index_text_lists_every_guide() {
        let t = index_text();
        for g in GUIDES {
            assert!(t.contains(g.id), "列表缺少 {}", g.id);
            assert!(t.contains(g.title), "列表缺少标题 {}", g.title);
        }
    }

    /// 没有 `--guide` 时不能抢走打包/关卡那条路。
    #[test]
    fn cli_is_inert_without_guide_flag() {
        let args = vec!["--build".to_string(), "--project".to_string()];
        assert!(cli(&args).is_none());
    }

    /// 未知 id：退出码非 0（候选由 `suggest` 打印）。
    #[test]
    fn cli_unknown_id_fails_with_candidates() {
        assert!(!suggest("2d-edit").is_empty());
        // "2d-edit" 现在是「id 前缀」唯一命中 → 直接整篇（退出码 0）；
        // 真正的零命中（谁也匹配不上）才是 2 + 候选。
        assert_eq!(
            cli(&["--guide".to_string(), "2d-edit".to_string()]),
            Some(0)
        );
        assert_eq!(
            cli(&["--guide".to_string(), "zzz-nothing".to_string()]),
            Some(2)
        );
    }

    // ── 模糊匹配（D 线，2026-12-15）────────────────────────────────────────
    #[test]
    fn rank_prefix_hits_all_2d_guides() {
        let ids: Vec<&str> = rank("2d").iter().map(|h| h.guide.id).collect();
        assert_eq!(ids, vec!["2d-api", "2d-editor", "2d-engine"], "前缀档应正好三篇：{ids:?}");
        assert!(rank("2d").iter().all(|h| h.tier == 1), "必须是 id 前缀档");
    }

    #[test]
    fn round2_new_guides_registered_and_id_safe() {
        // 第二轮新增的 4 篇：id 必须存在、正文非空，且不能以 `2d-` 开头
        // （否则会破坏 rank_prefix_hits_all_2d_guides 的精确前缀断言），
        // 也不能含 `api` 子串（否则 rank("api") 不再唯一命中 2d-api）。
        for id in ["3d-tutorial", "errors-v2", "component-fields", "gap2d-closeout"] {
            let g = find(id).unwrap_or_else(|| panic!("缺少 guide: {id}"));
            assert!(!g.body.trim().is_empty(), "{id} 正文为空");
            assert!(!id.starts_with("2d-"), "{id} 不能以 2d- 开头");
            assert!(!id.contains("api"), "{id} 不能含 api 子串");
        }
        // 旧 errors / 3d-editor 保留为独立 guide。
        assert!(find("errors").is_some());
        assert!(find("3d-editor").is_some());
        // `--guide 3d` 至少能命中新 3D 教程（前缀档多命中时由 CLI 列候选）。
        let ids: Vec<&str> = rank("3d").iter().map(|h| h.guide.id).collect();
        assert!(ids.contains(&"3d-tutorial"), "3d 前缀应命中新教程：{ids:?}");
    }

    #[test]
    fn rank_exact_id_beats_everything() {
        // "pack" 在别的正文里也出现过，但 id 精确必须独占（不降级到正文档）。
        let hits = rank("pack");
        assert_eq!(hits.len(), 1, "精确 id 必须唯一命中：{hits:?}");
        assert_eq!(hits[0].guide.id, "pack");
        assert_eq!(hits[0].tier, 0);
    }

    #[test]
    fn rank_id_substring_is_single_hit_for_api() {
        let hits = rank("api");
        assert_eq!(hits.len(), 1, "id 子串档一旦命中就不再往正文档落：{hits:?}");
        assert_eq!(hits[0].guide.id, "2d-api");
        assert_eq!(hits[0].tier, 2);
    }

    #[test]
    fn rank_screen_to_world_ranks_2d_api_first() {
        let hits = rank("screen_to_world");
        assert!(!hits.is_empty(), "2d-api 必须能被 screen_to_world 命中");
        assert_eq!(hits[0].guide.id, "2d-api", "正文/简介出现次数最多的那篇排第一");
        // 第二轮把 screen_to_world 写进了 2d-api 简介，命中档由纯正文 tier4 提升到
        // 标题/简介 tier3；两者都算正确，关键是首条仍是 2d-api。
        assert!(
            matches!(hits[0].tier, 3 | 4),
            "应落在标题/简介(3)或正文(4)档，实际 tier={}",
            hits[0].tier
        );
    }

    #[test]
    fn rank_subsequence_hits_without_exact_id() {
        // `gde` 不是任何 id 的连续子串（id 集合固定，这条不随正文增长漂移）。
        assert!(
            GUIDES
                .iter()
                .all(|g| !g.id.to_ascii_lowercase().contains("gde")),
            "gde 不应是任何 guide id 的连续子串"
        );

        // 子序列原语：g…d…e 按顺序命中 2d-editor 的 id/标题/简介。直接在固定元数据上
        // 断言，不依赖正文是否恰好出现连续 "gde"——文档增长可能引入（如 DragDemo 含
        // 连续的 gde），那时 rank 会按设计在更强的正文子串档（tier4）短路。
        let editor = find("2d-editor").expect("2d-editor guide 必须存在");
        let editor_hay = format!(
            "{} {} {}",
            editor.id, editor.title, editor.summary
        )
        .to_ascii_lowercase();
        assert!(
            subsequence_at(&editor_hay, "gde").is_some(),
            "2d-editor 的 id/标题/简介应能子序列匹配 gde：{editor_hay}"
        );

        // rank 只返回首个非空档（强档一旦命中就不落到子序列档）。因此端到端的 tier5
        // 兜底用「运行时自适应挑选」的查询验证：它必须是某篇 id 的非连续二字符子序列，
        // 且在所有 id/标题/简介/正文中都不是连续子串，从而保证只走子序列档。候选随
        // 文档增长自适应，避免再被新正文打破。
        let all_hay: Vec<String> = GUIDES
            .iter()
            .map(|x| {
                format!("{} {} {} {}", x.id, x.title, x.summary, x.body).to_ascii_lowercase()
            })
            .collect();
        let mut picked: Option<(String, &'static str)> = None;
        'outer: for g in GUIDES {
            let id = g.id.to_ascii_lowercase();
            let chars: Vec<char> = id.chars().collect();
            for i in 0..chars.len() {
                for j in (i + 2)..chars.len() {
                    let q: String = [chars[i], chars[j]].iter().collect();
                    if all_hay.iter().any(|h| h.contains(&q)) {
                        continue;
                    }
                    let hits = rank(&q);
                    if !hits.is_empty()
                        && hits.iter().all(|h| h.tier == 5)
                        && hits.iter().any(|h| h.guide.id == g.id)
                    {
                        picked = Some((q, g.id));
                        break 'outer;
                    }
                }
            }
        }
        let (q, expected_id) = picked.expect(
            "应能找到一个纯子序列查询；若所有 id 的非连续二字符组合都已成为正文连续串，\
             说明文档已覆盖全部短查询，tier5 由上面的 subsequence_at 原语断言兜底",
        );
        let hits = rank(&q);
        assert!(hits.iter().all(|h| h.tier == 5), "查询 {q:?} 应只走子序列档：{hits:?}");
        assert!(
            hits.iter().any(|h| h.guide.id == expected_id),
            "子序列查询 {q:?} 应命中来源 id {expected_id}"
        );
    }

    #[test]
    fn cli_multi_hit_lists_candidates_and_exits_2() {
        assert_eq!(cli(&["--guide".to_string(), "2d".to_string()]), Some(2));
    }

    #[test]
    fn cli_list_filters_by_keyword() {
        assert_eq!(
            cli(&[
                "--guide".to_string(),
                "list".to_string(),
                "api".to_string()
            ]),
            Some(0)
        );
        assert_eq!(
            cli(&[
                "--guide".to_string(),
                "list".to_string(),
                "zzz-nothing".to_string()
            ]),
            Some(2)
        );
    }

    #[test]
    fn cli_list_and_known_id_succeed() {
        assert_eq!(cli(&["--guide".to_string(), "list".to_string()]), Some(0));
        assert_eq!(
            cli(&["--guide".to_string(), "2d-editor".to_string()]),
            Some(0)
        );
        // 大小写不敏感：`2D-Editor` 也要命中（否则 Windows 用户很容易踩）。
        assert_eq!(
            cli(&["--guide".to_string(), "2D-Editor".to_string()]),
            Some(0)
        );
    }

    /// `--out` 写出来的文件必须**逐字节**等于内嵌正文（UTF-8、无 BOM）。
    #[test]
    fn cli_out_writes_exact_bytes() {
        let dir = std::env::temp_dir().join(format!("becf-guide-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("g.md");
        let args = vec![
            "--guide".to_string(),
            "errors".to_string(),
            "--out".to_string(),
            out.display().to_string(),
        ];
        assert_eq!(cli(&args), Some(0));
        let bytes = std::fs::read(&out).unwrap();
        let body = find("errors").unwrap().body.as_bytes();
        assert_eq!(bytes, body, "写出内容必须与内嵌正文逐字节一致");
        assert_ne!(bytes.first().copied(), Some(0xEF), "不许带 UTF-8 BOM");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
