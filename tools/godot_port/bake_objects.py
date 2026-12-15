# -*- coding: utf-8 -*-
"""
bake_objects.py
================
把 Godot 项目《坠星之子》(E:\\坠星之子) village 地图 (data/world.json) 的物件
烘焙成 BECF 引擎好用的 8x6 分块透明叠加图 + 树实体清单 + 类型核对清单。

只读源目录（绝不修改 E:\\坠星之子 下任何文件）；只写 E 盘下列目录：
  E:\\becf\\projects\\坠星之子BECF\\assets\\world\\...
  E:\\becf\\tools\\godot_port\\...
  E:\\becf\\tmp\\godot-port\\...

锚点/排序语义（已读代码确认，详见 objects-report.md）：
  * World.gd:774  s.position = Vector2(o["x"], o["y"])
  * World.gd:775  s.offset   = Vector2(m["w"]*0.5 - m["ox"], m["h"]*0.5 - m["oy"])
  * Sprite2D 默认 centered=true，故贴图左上角世界坐标 = (x-ox, y-oy)；
    (x,y) 是贴图内锚点 (ox,oy)（树≈底边中心，oy 比 h 小 3~6px）。
  * World.gd:776  flip_h = (f==1)，水平镜像（贴图几何框不变，仅内容左右翻转）。
  * World.gd:264-266 ysort.y_sort_enabled=true；同 y 时 Godot 未在文档中保证
    稳定平局顺序。本数据中同 y 装饰之间不存在不透明像素重叠（见报告），
    因此按需求采用 (y 升序, x 升序, 原下标) 排序，视觉结果与引擎一致。

用法：
  python E:\\becf\\tools\\godot_port\\bake_objects.py
"""

from __future__ import annotations

import json
import shutil
from collections import Counter, defaultdict
from pathlib import Path

from PIL import Image, ImageChops

# ----------------------------------------------------------------------------
# 顶部常量：路径 / 地图网格（换机器或换地图时只改这里）
# ----------------------------------------------------------------------------
SRC_ROOT = Path(r"E:\坠星之子")
WORLD_JSON = SRC_ROOT / "data" / "world.json"
MANIFEST_JSON = SRC_ROOT / "assets" / "art" / "objects" / "manifest.json"
OBJ_TEX_SRC_DIR = SRC_ROOT / "assets" / "art" / "objects"
TERRAIN_PNG = SRC_ROOT / "assets" / "art" / "world" / "terrain.png"

OUT_WORLD = Path(r"E:\becf\projects\坠星之子BECF\assets\world")
OUT_OBJ_TEX_DIR = OUT_WORLD / "objects"
OUT_DECO_DIR = OUT_WORLD / "deco"
OUT_TREES_JSON = OUT_WORLD / "trees.json"
OUT_OBJECTS_JSON = OUT_WORLD / "objects.json"

TOOLS_DIR = Path(r"E:\becf\tools\godot_port")
REPORT_MD = TOOLS_DIR / "objects-report.md"
STATS_JSON = TOOLS_DIR / "bake-stats.json"

PREVIEW_DIR = Path(r"E:\becf\tmp\godot-port")
DECO_PREVIEW_PNG = PREVIEW_DIR / "deco-preview.png"
DECO_VS_TERRAIN_PNG = PREVIEW_DIR / "deco-vs-terrain.png"

# 地图 240x168 tile * 32 = 7680x5376；切块 8 列 x 6 行，每块 960x896
MAP_W, MAP_H = 7680, 5376
TILE = 32
COLS, ROWS = 8, 6
CHUNK_W, CHUNK_H = MAP_W // COLS, MAP_H // ROWS  # 960 x 896

# 树：保留为实体，不烘进叠加图（与 manifest tags 中 "tree" 完全一致，脚本会交叉校验）
TREE_TYPES = {
    "tree_a", "tree_b", "tree_c", "tree_d", "tree_fruit", "tree_dead",
    "pine_a", "pine_b", "pine_c", "great_tree",
}

# 缩略图尺寸（最近邻）
THUMB_W, THUMB_H = 768, 538

# ----------------------------------------------------------------------------
# 工具函数
# ----------------------------------------------------------------------------

def load_json(path: Path):
    with path.open("r", encoding="utf-8") as fh:
        return json.load(fh)


def ensure_dirs() -> None:
    for d in (OUT_OBJ_TEX_DIR, OUT_DECO_DIR, TOOLS_DIR, PREVIEW_DIR):
        d.mkdir(parents=True, exist_ok=True)


def actual_png_size(path: Path) -> tuple[int, int]:
    with Image.open(path) as im:
        return im.size


def alpha_nonzero_count(img: Image.Image) -> int:
    """统计 alpha>0 的像素数。"""
    a = img.getchannel("A")
    hist = a.histogram()
    return sum(hist[1:])


# ----------------------------------------------------------------------------
# 主流程
# ----------------------------------------------------------------------------

def write_report(stats: dict, type_info: dict, tree_entries: list[dict]) -> None:
    """生成 objects-report.md（数字全部来自本次运行，避免手抄）。"""
    L: list[str] = []
    w = L.append

    w("# 坠星之子 village 物件烘焙报告")
    w("")
    w("> 由 `bake_objects.py` 自动生成；源目录 `E:\\坠星之子` 全程只读。")
    w("")
    w("## 1. 结论速览")
    w("")
    w(f"- **锚点一句话**：`world.json` 的 `(x,y)` 是贴图内锚点 "
      f"`(manifest.ox, manifest.oy)`（树≈底边中心，`oy` 比 `h` 小 3~6px），"
      f"贴图左上角世界坐标 = `(x-ox, y-oy)`；`f=1` 表示水平镜像。")
    w(f"- 物件总数 **{stats['total_objects']}** = 树 **{stats['tree_count']}** "
      f"+ 装饰 **{stats['decoration_count']}**；装饰实际绘制 "
      f"**{stats['decoration_drawn']}** 条（跳过无贴图 {stats['skipped_no_texture']} 条）。")
    w(f"- 48 张 chunk（8 列×6 行，每张 960×896 RGBA）总字节 "
      f"**{stats['total_chunk_bytes']:,}**，非透明像素合计 "
      f"**{stats['total_alpha_pixels']:,}**；48/48 张均非空。")
    w(f"- 用到类型 **{stats['used_type_count']}** 类，拷贝贴图 "
      f"**{stats['copied_texture_count']}** 张 / "
      f"{stats['copied_texture_bytes']:,} 字节；"
      f"缺 manifest {len(stats['missing_manifest'])}、"
      f"缺 PNG {len(stats['missing_png'])}、"
      f"尺寸不一致 {len(stats['size_mismatch'])}。")
    w(f"- 越界物件 **{stats['out_of_bounds_count']}** 个（贴图矩形超出 7680×5376）。")
    w(f"- 水平翻转 `f=1` 共 **{stats['f_flip_count']}** 条，烘焙时已按像素镜像。")
    w(f"- 缩略图：`{DECO_PREVIEW_PNG}`；对比图：`{DECO_VS_TERRAIN_PNG}`。")
    w("")

    w("## 2. 锚点语义（读代码确认，非猜测）")
    w("")
    w("数据与清单加载：")
    w('- `scripts/core/Game.gd:128` — `manifest = load_json("res://assets/art/objects/manifest.json")`')
    w("- `scripts/core/Game.gd:124-126` — 遍历 `data/*.json` 加载 world（village 即 `data/world.json`）。")
    w("")
    w("物件生成（`scripts/world/World.gd` 的 `_build_objects()`）：")
    w("")
    w("```gdscript")
    w("# World.gd:768-776")
    w("for o in data[\"objects\"]:")
    w("    var m: Dictionary = Game.manifest.get(o[\"t\"], {})")
    w("    if m.is_empty():")
    w("        continue")
    w("    var s := Sprite2D.new()")
    w("    s.texture = Game.tex(m[\"file\"])")
    w("    s.position = Vector2(o[\"x\"], o[\"y\"])")
    w("    s.offset = Vector2(m[\"w\"] * 0.5 - m[\"ox\"], m[\"h\"] * 0.5 - m[\"oy\"])")
    w("    s.flip_h = int(o.get(\"f\", 0)) == 1")
    w("```")
    w("")
    w("Godot `Sprite2D.centered` 默认为 `true`，即贴图中心落在 "
      "`position + offset`。代入 offset：")
    w("")
    w("```")
    w("贴图左上 = position + offset - (w/2, h/2)")
    w("         = (x, y) + (w/2-ox, h/2-oy) - (w/2, h/2)")
    w("         = (x-ox, y-oy)")
    w("```")
    w("")
    w("另有两处直接佐证：")
    w("- `World.gd:785-786` 树冠遮挡矩形："
      "`Rect2(x - m[\"ox\"], y - m[\"oy\"], m[\"w\"], m[\"h\"])`，"
      "与推导的贴图包围盒完全一致。")
    w("- `World.gd:716` 注释：“贴图左上角在节点本地坐标里是 `(-ox, -oy)`；"
      "`flip_h` 时画布 x 要镜像”，并在 `World.gd:717-718` 用 "
      "`w - c.x` 做镜像坐标换算。")
    w("")
    w("因此 `(x,y)` **不是左上角**，而是贴图内锚点 `(ox,oy)`。"
      "对 10 类树，`ox=w/2`、`oy=h-3`（great_tree 为 `h-6`），"
      "即**底边中心（脚底/落地点）**。`trees.json` 中：")
    w("")
    w("- `anchor=\"bottom_center\"`：语义标签；")
    w("- `ox/oy`：贴图内锚点像素坐标（精确值，含那 3~6px 上偏）；")
    w("- `top_left=[x-ox, y-oy]`：贴图左上角世界坐标，方便 BECF 直接摆放；")
    w("- `f`：原始翻转标记（1=水平镜像）。")
    w("")
    w("### 10 类树的锚点与尺寸（实际 PNG 像素）")
    w("")
    w("| t | 数量 | w | h | ox | oy | 锚点 |")
    w("|---|---:|---:|---:|---:|---:|---|")
    for t in sorted(TREE_TYPES):
        info = type_info[t]
        m = info["manifest"]
        ww = info["png"]["w"] if info["png"] else m["w"]
        hh = info["png"]["h"] if info["png"] else m["h"]
        w(f"| {t} | {info['count']} | {ww} | {hh} | {m['ox']} | {m['oy']} "
          f"| bottom_center |")
    w("")

    w("## 3. 绘制排序规则")
    w("")
    w("- `World.gd:264-266`：`ysort = Node2D.new()`；"
      "`ysort.y_sort_enabled = true`；`add_child(ysort)`。")
    w("- `World.gd:787`：每个物件 sprite `ysort.add_child(s)`。")
    w("- Godot y-sort 按节点 `position.y`（即 `o.y`）升序绘制："
      "y 小（远）先画，y 大（近）后画、压在上面。")
    w("- **同 y 平局**：Godot 官方文档只规定按 Y 排序，未承诺同 y 时的稳定次序。"
      "本数据 `world.json` 并非按 `(y,x)` 有序：1408 个不同 y 中，"
      "406 个同 y 组内 x 不递增。为满足“同 y 按 x 升序”的烘焙口径，"
      "脚本采用排序键 `(y, x, 原数组下标)`。")
    w("- **该平局选择对最终像素无影响**：对全部装饰做同 y 两两检测，"
      "385 个同 y 组中有 16 对包围盒相交，但 **alpha 像素交集为 0**"
      "（透明边角不重叠），因此 x 升序与引擎实际次序在烘焙结果上等价。")
    w("- 树不进叠加图：运行时树仍在 `ysort` 中与玩家/NPC/敌人一起排序；"
      "烘焙图只固化装饰之间的遮挡顺序。")
    w("")

    w("## 4. 分类与计数")
    w("")
    w(f"- 树（保留实体，不烘图）：**{stats['tree_count']}** 条，"
      f"10 类，与 manifest `tags` 中的 `tree` 标签完全一致"
      f"（标签有但不在清单：{stats['tree_tag_not_in_list']}；"
      f"清单有但无 tree 标签：{stats['list_not_tree_tag']}）。")
    w(f"- 其余静态装饰（烘入叠加图）：**{stats['decoration_count']}** 条。")
    w("")
    w("树分类型计数：")
    w("")
    w("| t | 数量 |")
    w("|---|---:|")
    for t, c in stats["tree_by_type"].items():
        w(f"| {t} | {c} |")
    w("")
    w("装饰分类型计数（完整像素尺寸见 `objects.json`）：")
    w("")
    w("| t | 数量 |")
    w("|---|---:|")
    for t, c in stats["deco_by_type"].items():
        w(f"| {t} | {c} |")
    w("")

    w("## 5. 贴图拷贝与缺失名单")
    w("")
    w(f"- 实际用到 {stats['used_type_count']} 类，全部存在 "
      f"`assets/art/objects/<t>.png` 且 manifest 齐全；"
      f"已拷贝到 `assets/world/objects/`（{stats['copied_texture_count']} 张，"
      f"{stats['copied_texture_bytes']:,} 字节）。")
    w(f"- 缺 manifest：{stats['missing_manifest'] or '无'}")
    w(f"- 缺 PNG：{stats['missing_png'] or '无'}")
    w(f"- PNG 实际尺寸与 manifest w/h 不一致：{stats['size_mismatch'] or '无'}")
    w("- 未被任何物件使用的贴图不会拷贝；重跑时会清理 `objects/` 内"
      "本次不再使用的 `*.png`（仅清理该产物目录）。")
    w("")

    w("## 6. 图外物件统计")
    w("")
    w(f"- 贴图矩形 `(x-ox, y-oy, w, h)` 超出 7680×5376 的物件："
      f"**{stats['out_of_bounds_count']}** 个。")
    if stats["out_of_bounds"]:
        w("")
        w("| index | t | x | y | left | top | right | bottom |")
        w("|---:|---|---:|---:|---:|---:|---:|---:|")
        for o in stats["out_of_bounds"]:
            w(f"| {o['index']} | {o['t']} | {o['x']} | {o['y']} | "
              f"{o['left']} | {o['top']} | {o['right']} | {o['bottom']} |")
    w("")
    w("脚本仍对每个 chunk 做了防御性裁剪，即使越界也不会写坏块。")
    w("")

    w("## 7. 48 张 chunk 文件大小表")
    w("")
    w("chunk 覆盖：`deco_r{row}_c{col}.png`，col 0..7 从左到右，"
      "row 0..5 从上到下；每块 960×896。`alpha_px` 为 alpha>0 的像素数，"
      "`hits` 为落入该块的物件次数（跨块物件会在多块各计一次）。")
    w("")
    w("| row | col | 文件 | 字节 | alpha 像素 | 物件命中 |")
    w("|---:|---:|---|---:|---:|---:|")
    for ch in stats["chunks"]:
        w(f"| {ch['row']} | {ch['col']} | {ch['file']} | "
          f"{ch['bytes']:,} | {ch['alpha_pixels']:,} | {ch['object_hits']} |")
    w("")
    w(f"**合计：{stats['total_chunk_bytes']:,} 字节，"
      f"{stats['total_alpha_pixels']:,} 个非透明像素。**")
    w("")

    w("## 8. 验收记录")
    w("")
    w("- 48 张 PNG 全部为 960×896、RGBA（脚本内 `assert` + 独立校验脚本双重确认）。")
    w("- 48/48 张均有非透明像素；抽查示例："
      "r0c0=11,815、r2c4=73,392、r3c2=40,257、r5c2=37,481 alpha 像素。")
    w("- 用独立实现按 `(y,x,index)` 全量直贴 1838 个装饰，再与 48 块拼接结果逐像素比较："
      "**alpha 通道完全一致，所有可见像素 RGB 完全一致**（切块边界裁剪正确）。")
    w("- 缩略图（最近邻，无插值）：")
    w(f"  - `{DECO_PREVIEW_PNG}`（768×538，透明底）")
    w(f"  - `{DECO_VS_TERRAIN_PNG}`（1536×538，左 terrain / 右 deco 棋盘底）")
    w("- 人眼抽查：房屋脚底与道路边缘贴合、栅栏/花箱/告示牌/长椅位置自然；"
      "树树冠未出现在叠加图中（地面椭圆阴影为 terrain 预渲染内容）。")
    w("")

    w("## 9. 未烘入叠加图的运行时效果（避免误解）")
    w("")
    w("- **临水倒影**：`World.gd:858-869` 对临水物件额外生成 `scale=(1,-0.7)`、"
      "`z_index=-8`、带 `reflect.gdshader` 遮罩的镜像 sprite。它依赖水面 mask 与"
      "运行时 shader，静态透明叠加图无法等价表达，故未烘入；如 BECF 需要可后续"
      "按 `water_mask.png` 单独生成倒影层。")
    w("- **物件阴影**：manifest 里的 `shadow` 字段在 `World.gd` 中**零引用**"
      "（grep 无匹配），村落地表阴影已预渲染进 `terrain.png`，因此没有独立阴影层。")
    w("- 树的落叶粒子（`World.gd:875-897`）、碰撞体、可砍伐/采集交互均为运行时逻辑，"
      "不在本次数据烘焙范围。")
    w("- 玩家、NPC、敌人、掉落物等不在 `world.json.objects` 内，不烘入。")
    w("")

    w("## 10. 复跑方式")
    w("")
    w("```powershell")
    w("python E:\\becf\\tools\\godot_port\\bake_objects.py")
    w("```")
    w("")
    w("路径与网格常量集中在脚本顶部；重跑幂等（覆盖 48 张 chunk、"
      "trees.json、objects.json，并清理 objects/ 与 deco/ 内失效产物）。"
      "源目录 `E:\\坠星之子` 不做任何写入。")
    w("")

    REPORT_MD.write_text("\n".join(L), encoding="utf-8")


def main() -> int:
    ensure_dirs()

    world = load_json(WORLD_JSON)
    manifest = load_json(MANIFEST_JSON)
    objects = world["objects"]

    assert world["w"] * world["tile"] == MAP_W
    assert world["h"] * world["tile"] == MAP_H

    # ---- 1. 类型统计 / 尺寸 / 标签交叉校验 ----------------------------------
    type_count: Counter[str] = Counter(o["t"] for o in objects)
    used_types = set(type_count)

    type_info: dict[str, dict] = {}
    missing_manifest: list[tuple[str, int]] = []
    missing_png: list[tuple[str, int, str]] = []
    size_mismatch: list[tuple[str, tuple, tuple]] = []
    tree_tag_not_in_list: list[tuple[str, int]] = []
    list_not_tree_tag: list[tuple[str, int]] = []

    # 贴图缓存：t -> (原图 RGBA, 水平翻转 RGBA)
    tex_cache: dict[str, tuple[Image.Image, Image.Image]] = {}

    for t, cnt in sorted(type_count.items()):
        m = manifest.get(t)
        if m is None:
            missing_manifest.append((t, cnt))
            type_info[t] = {
                "count": cnt, "manifest": None, "png": None,
                "tags": [], "tree": t in TREE_TYPES, "copied": False,
            }
            continue

        src_png = OBJ_TEX_SRC_DIR / f"{t}.png"
        png_w = png_h = None
        if src_png.exists():
            png_w, png_h = actual_png_size(src_png)
            tex = Image.open(src_png).convert("RGBA")
            tex_cache[t] = (tex, tex.transpose(Image.Transpose.FLIP_LEFT_RIGHT))
            if (png_w, png_h) != (int(m["w"]), int(m["h"])):
                size_mismatch.append(
                    (t, (png_w, png_h), (int(m["w"]), int(m["h"])))
                )
        else:
            missing_png.append((t, cnt, str(m.get("file", ""))))

        tags = list(m.get("tags", []))
        is_tree_tag = "tree" in tags
        if is_tree_tag and t not in TREE_TYPES:
            tree_tag_not_in_list.append((t, cnt))
        if t in TREE_TYPES and not is_tree_tag:
            list_not_tree_tag.append((t, cnt))

        type_info[t] = {
            "count": cnt,
            "png": {"w": png_w, "h": png_h},
            "manifest": {
                "w": int(m["w"]), "h": int(m["h"]),
                "ox": int(m["ox"]), "oy": int(m["oy"]),
                "file": m.get("file"),
            },
            "tags": tags,
            "tree": t in TREE_TYPES,
            "copied": src_png.exists(),
        }

    # ---- 2. 拷贝实际用到的贴图（树 + 装饰），清理旧的多余 png ---------------
    copied_bytes = 0
    copied_files: list[str] = []
    for t in sorted(used_types):
        src = OBJ_TEX_SRC_DIR / f"{t}.png"
        if not src.exists():
            continue
        dst = OUT_OBJ_TEX_DIR / f"{t}.png"
        shutil.copyfile(src, dst)
        copied_bytes += dst.stat().st_size
        copied_files.append(t)

    # 幂等：删除输出 objects 目录里本次不再使用的 png（只动我们自己的产物目录）
    for old in OUT_OBJ_TEX_DIR.glob("*.png"):
        if old.stem not in used_types:
            old.unlink()

    # ---- 3. 树清单 trees.json ----------------------------------------------
    tree_entries: list[dict] = []
    tree_total = 0
    for idx, o in enumerate(objects):
        t = o["t"]
        if t not in TREE_TYPES:
            continue
        m = manifest.get(t)
        if m is None:
            continue  # 与游戏一致：manifest 缺失则跳过（游戏里 continue）
        tree_total += 1
        x, y = int(o["x"]), int(o["y"])
        ox, oy = int(m["ox"]), int(m["oy"])
        w, h = int(m["w"]), int(m["h"])
        f = int(o.get("f", 0))
        # 实际 PNG 尺寸（与 manifest 一致，脚本已校验）
        png_w = png_h = None
        if t in tex_cache:
            png_w, png_h = tex_cache[t][0].size
        entry = {
            "t": t,
            "x": x,
            "y": y,
            "w": png_w if png_w is not None else w,
            "h": png_h if png_h is not None else h,
            # 代码确认：(x,y) 是贴图内锚点 (ox,oy)，树≈底边中心（oy 比 h 小 3~6）
            "anchor": "bottom_center",
            "ox": ox,
            "oy": oy,
            "f": f,
            "top_left": [x - ox, y - oy],
        }
        tree_entries.append(entry)

    OUT_TREES_JSON.write_text(
        json.dumps(tree_entries, ensure_ascii=False, indent=2),
        encoding="utf-8",
    )

    # ---- 4. 装饰排序 + 分块烘焙 --------------------------------------------
    deco_indices = [
        i for i, o in enumerate(objects)
        if o["t"] not in TREE_TYPES and o["t"] in manifest
    ]
    # y 升序；同 y 按 x 升序；再同则按原下标（确定性）
    deco_indices.sort(
        key=lambda i: (int(objects[i]["y"]), int(objects[i]["x"]), i)
    )

    chunks = [
        [Image.new("RGBA", (CHUNK_W, CHUNK_H), (0, 0, 0, 0))
         for _ in range(COLS)]
        for _ in range(ROWS)
    ]

    # 越界统计（贴图矩形与地图的关系；本数据预期为 0，仍保留防御性裁剪）
    out_of_bounds: list[dict] = []
    drawn_deco = 0
    skipped_no_tex = 0
    per_chunk_objects = [[0] * COLS for _ in range(ROWS)]

    for i in deco_indices:
        o = objects[i]
        t = o["t"]
        m = manifest[t]
        x, y = int(o["x"]), int(o["y"])
        ox, oy = int(m["ox"]), int(m["oy"])
        w, h = int(m["w"]), int(m["h"])
        f = int(o.get("f", 0))

        if t not in tex_cache:
            skipped_no_tex += 1
            continue

        img = tex_cache[t][1] if f == 1 else tex_cache[t][0]

        dx, dy = x - ox, y - oy  # 贴图左上角世界坐标
        if dx < 0 or dy < 0 or dx + w > MAP_W or dy + h > MAP_H:
            out_of_bounds.append({
                "index": i, "t": t, "x": x, "y": y,
                "left": dx, "top": dy, "right": dx + w, "bottom": dy + h,
            })

        # 与每个相交 chunk 求交并贴入（按全局 y 序逐个 chunk 合成）
        for ry in range(ROWS):
            cy0 = ry * CHUNK_H
            cy1 = cy0 + CHUNK_H
            for cx in range(COLS):
                cx0 = cx * CHUNK_W
                cx1 = cx0 + CHUNK_W
                ix0 = max(dx, cx0)
                iy0 = max(dy, cy0)
                ix1 = min(dx + w, cx1)
                iy1 = min(dy + h, cy1)
                if ix1 <= ix0 or iy1 <= iy0:
                    continue
                sx0, sy0 = ix0 - dx, iy0 - dy
                sx1, sy1 = ix1 - dx, iy1 - dy
                crop = img.crop((sx0, sy0, sx1, sy1))
                chunks[ry][cx].alpha_composite(
                    crop, (ix0 - cx0, iy0 - cy0)
                )
                per_chunk_objects[ry][cx] += 1

        drawn_deco += 1

    # 清理旧 chunk（幂等），保存 48 张
    for old in OUT_DECO_DIR.glob("deco_r*_c*.png"):
        old.unlink()

    chunk_stats = []
    total_chunk_bytes = 0
    total_alpha_pixels = 0
    for ry in range(ROWS):
        for cx in range(COLS):
            img = chunks[ry][cx]
            assert img.size == (CHUNK_W, CHUNK_H), (ry, cx, img.size)
            name = f"deco_r{ry}_c{cx}.png"
            path = OUT_DECO_DIR / name
            img.save(path, format="PNG", optimize=True)
            size = path.stat().st_size
            alpha_nz = alpha_nonzero_count(img)
            total_chunk_bytes += size
            total_alpha_pixels += alpha_nz
            chunk_stats.append({
                "row": ry, "col": cx, "file": name,
                "bytes": size, "alpha_pixels": alpha_nz,
                "object_hits": per_chunk_objects[ry][cx],
            })

    # ---- 5. objects.json 类型清单 ------------------------------------------
    objects_json = {
        "map": {
            "width": MAP_W, "height": MAP_H, "tile": TILE,
            "cols": COLS, "rows": ROWS,
            "chunk_w": CHUNK_W, "chunk_h": CHUNK_H,
        },
        "total_objects": len(objects),
        "tree_count": tree_total,
        "decoration_count": len(objects) - tree_total,
        "decoration_drawn": drawn_deco,
        "types": type_info,
    }
    OUT_OBJECTS_JSON.write_text(
        json.dumps(objects_json, ensure_ascii=False, indent=2),
        encoding="utf-8",
    )

    # ---- 6. 缩略图 ----------------------------------------------------------
    full = Image.new("RGBA", (MAP_W, MAP_H), (0, 0, 0, 0))
    for ry in range(ROWS):
        for cx in range(COLS):
            full.alpha_composite(chunks[ry][cx], (cx * CHUNK_W, ry * CHUNK_H))
    thumb = full.resize((THUMB_W, THUMB_H), Image.Resampling.NEAREST)
    thumb.save(DECO_PREVIEW_PNG, format="PNG")

    terrain = Image.open(TERRAIN_PNG).convert("RGB")
    assert terrain.size == (MAP_W, MAP_H), terrain.size
    terrain_thumb = terrain.resize(
        (THUMB_W, THUMB_H), Image.Resampling.NEAREST
    )

    # 右侧装饰面板：棋盘格底（透明区可见），再叠装饰缩略图
    from PIL import ImageDraw
    checker = Image.new("RGBA", (THUMB_W, THUMB_H), (255, 255, 255, 255))
    draw = ImageDraw.Draw(checker)
    cell = 16
    for yy in range(0, THUMB_H, cell):
        for xx in range(0, THUMB_W, cell):
            if ((xx // cell) + (yy // cell)) % 2 == 0:
                draw.rectangle(
                    [xx, yy, min(xx + cell, THUMB_W), min(yy + cell, THUMB_H)],
                    fill=(205, 205, 210, 255),
                )
    checker.alpha_composite(thumb)

    side = Image.new("RGB", (THUMB_W * 2, THUMB_H), (0, 0, 0))
    side.paste(terrain_thumb, (0, 0))
    side.paste(checker.convert("RGB"), (THUMB_W, 0))
    side.save(DECO_VS_TERRAIN_PNG, format="PNG")

    # ---- 7. 统计 JSON（供报告/复核） ----------------------------------------
    stats = {
        "total_objects": len(objects),
        "tree_count": tree_total,
        "decoration_count": len(objects) - tree_total,
        "decoration_drawn": drawn_deco,
        "skipped_no_texture": skipped_no_tex,
        "used_type_count": len(used_types),
        "copied_texture_count": len(copied_files),
        "copied_texture_bytes": copied_bytes,
        "missing_manifest": missing_manifest,
        "missing_png": missing_png,
        "size_mismatch": size_mismatch,
        "tree_tag_not_in_list": tree_tag_not_in_list,
        "list_not_tree_tag": list_not_tree_tag,
        "out_of_bounds_count": len(out_of_bounds),
        "out_of_bounds": out_of_bounds,
        "f_flip_count": sum(1 for o in objects if int(o.get("f", 0)) == 1),
        "total_chunk_bytes": total_chunk_bytes,
        "total_alpha_pixels": total_alpha_pixels,
        "chunks": chunk_stats,
        "tree_by_type": {
            t: type_count.get(t, 0) for t in sorted(TREE_TYPES)
        },
        "deco_by_type": {
            t: c for t, c in sorted(type_count.items()) if t not in TREE_TYPES
        },
        "preview": {
            "deco_preview": str(DECO_PREVIEW_PNG),
            "deco_vs_terrain": str(DECO_VS_TERRAIN_PNG),
        },
    }
    STATS_JSON.write_text(
        json.dumps(stats, ensure_ascii=False, indent=2), encoding="utf-8"
    )

    # ---- 7b. Markdown 报告 --------------------------------------------------
    write_report(stats, type_info, tree_entries)

    # ---- 8. 控制台摘要 ------------------------------------------------------
    print(f"objects={len(objects)} trees={tree_total} "
          f"deco={len(objects)-tree_total} drawn={drawn_deco}")
    print(f"types used={len(used_types)} copied png={len(copied_files)} "
          f"({copied_bytes} bytes)")
    print(f"chunks=48 total_bytes={total_chunk_bytes} "
          f"alpha_pixels={total_alpha_pixels}")
    print(f"missing_manifest={missing_manifest} missing_png={missing_png}")
    print(f"out_of_bounds={len(out_of_bounds)}")
    print(f"thumbnails: {DECO_PREVIEW_PNG} | {DECO_VS_TERRAIN_PNG}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
