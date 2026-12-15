# 坠星之子 village 物件烘焙报告

> 由 `bake_objects.py` 自动生成；源目录 `E:\坠星之子` 全程只读。

## 1. 结论速览

- **锚点一句话**：`world.json` 的 `(x,y)` 是贴图内锚点 `(manifest.ox, manifest.oy)`（树≈底边中心，`oy` 比 `h` 小 3~6px），贴图左上角世界坐标 = `(x-ox, y-oy)`；`f=1` 表示水平镜像。
- 物件总数 **2840** = 树 **1002** + 装饰 **1838**；装饰实际绘制 **1838** 条（跳过无贴图 0 条）。
- 48 张 chunk（8 列×6 行，每张 960×896 RGBA）总字节 **806,480**，非透明像素合计 **612,744**；48/48 张均非空。
- 用到类型 **71** 类，拷贝贴图 **71** 张 / 157,487 字节；缺 manifest 0、缺 PNG 0、尺寸不一致 0。
- 越界物件 **0** 个（贴图矩形超出 7680×5376）。
- 水平翻转 `f=1` 共 **1183** 条，烘焙时已按像素镜像。
- 缩略图：`E:\becf\tmp\godot-port\deco-preview.png`；对比图：`E:\becf\tmp\godot-port\deco-vs-terrain.png`。

## 2. 锚点语义（读代码确认，非猜测）

数据与清单加载：
- `scripts/core/Game.gd:128` — `manifest = load_json("res://assets/art/objects/manifest.json")`
- `scripts/core/Game.gd:124-126` — 遍历 `data/*.json` 加载 world（village 即 `data/world.json`）。

物件生成（`scripts/world/World.gd` 的 `_build_objects()`）：

```gdscript
# World.gd:768-776
for o in data["objects"]:
    var m: Dictionary = Game.manifest.get(o["t"], {})
    if m.is_empty():
        continue
    var s := Sprite2D.new()
    s.texture = Game.tex(m["file"])
    s.position = Vector2(o["x"], o["y"])
    s.offset = Vector2(m["w"] * 0.5 - m["ox"], m["h"] * 0.5 - m["oy"])
    s.flip_h = int(o.get("f", 0)) == 1
```

Godot `Sprite2D.centered` 默认为 `true`，即贴图中心落在 `position + offset`。代入 offset：

```
贴图左上 = position + offset - (w/2, h/2)
         = (x, y) + (w/2-ox, h/2-oy) - (w/2, h/2)
         = (x-ox, y-oy)
```

另有两处直接佐证：
- `World.gd:785-786` 树冠遮挡矩形：`Rect2(x - m["ox"], y - m["oy"], m["w"], m["h"])`，与推导的贴图包围盒完全一致。
- `World.gd:716` 注释：“贴图左上角在节点本地坐标里是 `(-ox, -oy)`；`flip_h` 时画布 x 要镜像”，并在 `World.gd:717-718` 用 `w - c.x` 做镜像坐标换算。

因此 `(x,y)` **不是左上角**，而是贴图内锚点 `(ox,oy)`。对 10 类树，`ox=w/2`、`oy=h-3`（great_tree 为 `h-6`），即**底边中心（脚底/落地点）**。`trees.json` 中：

- `anchor="bottom_center"`：语义标签；
- `ox/oy`：贴图内锚点像素坐标（精确值，含那 3~6px 上偏）；
- `top_left=[x-ox, y-oy]`：贴图左上角世界坐标，方便 BECF 直接摆放；
- `f`：原始翻转标记（1=水平镜像）。

### 10 类树的锚点与尺寸（实际 PNG 像素）

| t | 数量 | w | h | ox | oy | 锚点 |
|---|---:|---:|---:|---:|---:|---|
| great_tree | 1 | 288 | 280 | 144 | 274 | bottom_center |
| pine_a | 178 | 64 | 112 | 32 | 109 | bottom_center |
| pine_b | 20 | 72 | 124 | 36 | 121 | bottom_center |
| pine_c | 125 | 56 | 96 | 28 | 93 | bottom_center |
| tree_a | 247 | 140 | 138 | 70 | 135 | bottom_center |
| tree_b | 229 | 140 | 138 | 70 | 135 | bottom_center |
| tree_c | 48 | 140 | 138 | 70 | 135 | bottom_center |
| tree_d | 120 | 148 | 146 | 74 | 143 | bottom_center |
| tree_dead | 1 | 112 | 120 | 56 | 117 | bottom_center |
| tree_fruit | 33 | 140 | 138 | 70 | 135 | bottom_center |

## 3. 绘制排序规则

- `World.gd:264-266`：`ysort = Node2D.new()`；`ysort.y_sort_enabled = true`；`add_child(ysort)`。
- `World.gd:787`：每个物件 sprite `ysort.add_child(s)`。
- Godot y-sort 按节点 `position.y`（即 `o.y`）升序绘制：y 小（远）先画，y 大（近）后画、压在上面。
- **同 y 平局**：Godot 官方文档只规定按 Y 排序，未承诺同 y 时的稳定次序。本数据 `world.json` 并非按 `(y,x)` 有序：1408 个不同 y 中，406 个同 y 组内 x 不递增。为满足“同 y 按 x 升序”的烘焙口径，脚本采用排序键 `(y, x, 原数组下标)`。
- **该平局选择对最终像素无影响**：对全部装饰做同 y 两两检测，385 个同 y 组中有 16 对包围盒相交，但 **alpha 像素交集为 0**（透明边角不重叠），因此 x 升序与引擎实际次序在烘焙结果上等价。
- 树不进叠加图：运行时树仍在 `ysort` 中与玩家/NPC/敌人一起排序；烘焙图只固化装饰之间的遮挡顺序。

## 4. 分类与计数

- 树（保留实体，不烘图）：**1002** 条，10 类，与 manifest `tags` 中的 `tree` 标签完全一致（标签有但不在清单：[]；清单有但无 tree 标签：[]）。
- 其余静态装饰（烘入叠加图）：**1838** 条。

树分类型计数：

| t | 数量 |
|---|---:|
| great_tree | 1 |
| pine_a | 178 |
| pine_b | 20 |
| pine_c | 125 |
| tree_a | 247 |
| tree_b | 229 |
| tree_c | 48 |
| tree_d | 120 |
| tree_dead | 1 |
| tree_fruit | 33 |

装饰分类型计数（完整像素尺寸见 `objects.json`）：

| t | 数量 |
|---|---:|
| association | 1 |
| banner | 2 |
| barn | 1 |
| barrel | 5 |
| bench | 6 |
| bridge_rail | 1 |
| bush_a | 17 |
| bush_b | 20 |
| bush_berry | 6 |
| cart | 3 |
| cave_mouth | 1 |
| crate | 4 |
| debris_0 | 1 |
| debris_1 | 1 |
| debris_2 | 1 |
| dock | 1 |
| doghouse | 1 |
| fence_h | 137 |
| fence_post | 2 |
| fence_v | 194 |
| flower_a | 162 |
| flower_b | 197 |
| flowerbed | 9 |
| fountain | 1 |
| grass_a | 241 |
| grass_b | 230 |
| grass_c | 253 |
| hay | 6 |
| herb_a | 27 |
| herb_b | 42 |
| herb_c | 16 |
| home | 1 |
| house_a | 1 |
| house_b | 1 |
| house_c | 1 |
| house_d | 1 |
| lamp_post | 12 |
| laundry | 1 |
| log | 15 |
| mushroom_a | 12 |
| mushroom_b | 24 |
| mushroom_c | 20 |
| mushroom_d | 27 |
| notice_board | 2 |
| reeds | 5 |
| rock_a | 35 |
| rock_b | 4 |
| rock_c | 5 |
| rock_d | 22 |
| ruin_house | 1 |
| ruin_pillar | 5 |
| ruin_stone | 9 |
| scarecrow | 5 |
| shop | 1 |
| signpost | 8 |
| slime_nest | 10 |
| stall | 1 |
| stone_lantern | 7 |
| stump | 9 |
| well | 1 |
| woodpile | 3 |

## 5. 贴图拷贝与缺失名单

- 实际用到 71 类，全部存在 `assets/art/objects/<t>.png` 且 manifest 齐全；已拷贝到 `assets/world/objects/`（71 张，157,487 字节）。
- 缺 manifest：无
- 缺 PNG：无
- PNG 实际尺寸与 manifest w/h 不一致：无
- 未被任何物件使用的贴图不会拷贝；重跑时会清理 `objects/` 内本次不再使用的 `*.png`（仅清理该产物目录）。

## 6. 图外物件统计

- 贴图矩形 `(x-ox, y-oy, w, h)` 超出 7680×5376 的物件：**0** 个。

脚本仍对每个 chunk 做了防御性裁剪，即使越界也不会写坏块。

## 7. 48 张 chunk 文件大小表

chunk 覆盖：`deco_r{row}_c{col}.png`，col 0..7 从左到右，row 0..5 从上到下；每块 960×896。`alpha_px` 为 alpha>0 的像素数，`hits` 为落入该块的物件次数（跨块物件会在多块各计一次）。

| row | col | 文件 | 字节 | alpha 像素 | 物件命中 |
|---:|---:|---|---:|---:|---:|
| 0 | 0 | deco_r0_c0.png | 11,752 | 11,815 | 19 |
| 0 | 1 | deco_r0_c1.png | 13,303 | 6,520 | 28 |
| 0 | 2 | deco_r0_c2.png | 11,408 | 7,928 | 26 |
| 0 | 3 | deco_r0_c3.png | 14,681 | 6,776 | 43 |
| 0 | 4 | deco_r0_c4.png | 12,528 | 6,020 | 40 |
| 0 | 5 | deco_r0_c5.png | 15,374 | 8,703 | 40 |
| 0 | 6 | deco_r0_c6.png | 17,223 | 18,536 | 31 |
| 0 | 7 | deco_r0_c7.png | 8,012 | 5,217 | 9 |
| 1 | 0 | deco_r1_c0.png | 10,996 | 4,445 | 19 |
| 1 | 1 | deco_r1_c1.png | 23,390 | 12,047 | 60 |
| 1 | 2 | deco_r1_c2.png | 16,467 | 7,750 | 46 |
| 1 | 3 | deco_r1_c3.png | 14,847 | 6,838 | 29 |
| 1 | 4 | deco_r1_c4.png | 11,049 | 4,280 | 20 |
| 1 | 5 | deco_r1_c5.png | 8,505 | 4,416 | 12 |
| 1 | 6 | deco_r1_c6.png | 8,594 | 3,725 | 12 |
| 1 | 7 | deco_r1_c7.png | 9,555 | 4,627 | 14 |
| 2 | 0 | deco_r2_c0.png | 14,495 | 6,606 | 24 |
| 2 | 1 | deco_r2_c1.png | 43,927 | 45,773 | 109 |
| 2 | 2 | deco_r2_c2.png | 36,767 | 31,641 | 90 |
| 2 | 3 | deco_r2_c3.png | 42,750 | 37,019 | 77 |
| 2 | 4 | deco_r2_c4.png | 43,035 | 73,392 | 41 |
| 2 | 5 | deco_r2_c5.png | 19,211 | 10,382 | 53 |
| 2 | 6 | deco_r2_c6.png | 8,469 | 3,640 | 11 |
| 2 | 7 | deco_r2_c7.png | 7,874 | 4,664 | 7 |
| 3 | 0 | deco_r3_c0.png | 21,399 | 14,460 | 52 |
| 3 | 1 | deco_r3_c1.png | 36,292 | 28,176 | 104 |
| 3 | 2 | deco_r3_c2.png | 35,131 | 40,257 | 161 |
| 3 | 3 | deco_r3_c3.png | 26,956 | 22,887 | 109 |
| 3 | 4 | deco_r3_c4.png | 21,776 | 15,370 | 53 |
| 3 | 5 | deco_r3_c5.png | 13,542 | 8,284 | 29 |
| 3 | 6 | deco_r3_c6.png | 14,680 | 8,292 | 28 |
| 3 | 7 | deco_r3_c7.png | 5,450 | 1,781 | 4 |
| 4 | 0 | deco_r4_c0.png | 11,262 | 4,355 | 21 |
| 4 | 1 | deco_r4_c1.png | 18,007 | 15,030 | 53 |
| 4 | 2 | deco_r4_c2.png | 19,779 | 16,603 | 90 |
| 4 | 3 | deco_r4_c3.png | 15,533 | 9,537 | 49 |
| 4 | 4 | deco_r4_c4.png | 15,242 | 7,892 | 28 |
| 4 | 5 | deco_r4_c5.png | 8,416 | 4,816 | 11 |
| 4 | 6 | deco_r4_c6.png | 7,860 | 2,992 | 10 |
| 4 | 7 | deco_r4_c7.png | 7,968 | 3,516 | 10 |
| 5 | 0 | deco_r5_c0.png | 11,220 | 4,081 | 19 |
| 5 | 1 | deco_r5_c1.png | 13,876 | 7,955 | 44 |
| 5 | 2 | deco_r5_c2.png | 32,181 | 37,481 | 86 |
| 5 | 3 | deco_r5_c3.png | 11,608 | 11,409 | 45 |
| 5 | 4 | deco_r5_c4.png | 10,449 | 4,155 | 19 |
| 5 | 5 | deco_r5_c5.png | 7,913 | 3,441 | 9 |
| 5 | 6 | deco_r5_c6.png | 6,882 | 2,444 | 8 |
| 5 | 7 | deco_r5_c7.png | 8,846 | 4,770 | 11 |

**合计：806,480 字节，612,744 个非透明像素。**

## 8. 验收记录

- 48 张 PNG 全部为 960×896、RGBA（脚本内 `assert` + 独立校验脚本双重确认）。
- 48/48 张均有非透明像素；抽查示例：r0c0=11,815、r2c4=73,392、r3c2=40,257、r5c2=37,481 alpha 像素。
- 用独立实现按 `(y,x,index)` 全量直贴 1838 个装饰，再与 48 块拼接结果逐像素比较：**alpha 通道完全一致，所有可见像素 RGB 完全一致**（切块边界裁剪正确）。
- 缩略图（最近邻，无插值）：
  - `E:\becf\tmp\godot-port\deco-preview.png`（768×538，透明底）
  - `E:\becf\tmp\godot-port\deco-vs-terrain.png`（1536×538，左 terrain / 右 deco 棋盘底）
- 人眼抽查：房屋脚底与道路边缘贴合、栅栏/花箱/告示牌/长椅位置自然；树树冠未出现在叠加图中（地面椭圆阴影为 terrain 预渲染内容）。

## 9. 未烘入叠加图的运行时效果（避免误解）

- **临水倒影**：`World.gd:858-869` 对临水物件额外生成 `scale=(1,-0.7)`、`z_index=-8`、带 `reflect.gdshader` 遮罩的镜像 sprite。它依赖水面 mask 与运行时 shader，静态透明叠加图无法等价表达，故未烘入；如 BECF 需要可后续按 `water_mask.png` 单独生成倒影层。
- **物件阴影**：manifest 里的 `shadow` 字段在 `World.gd` 中**零引用**（grep 无匹配），村落地表阴影已预渲染进 `terrain.png`，因此没有独立阴影层。
- 树的落叶粒子（`World.gd:875-897`）、碰撞体、可砍伐/采集交互均为运行时逻辑，不在本次数据烘焙范围。
- 玩家、NPC、敌人、掉落物等不在 `world.json.objects` 内，不烘入。

## 10. 复跑方式

```powershell
python E:\becf\tools\godot_port\bake_objects.py
```

路径与网格常量集中在脚本顶部；重跑幂等（覆盖 48 张 chunk、trees.json、objects.json，并清理 objects/ 与 deco/ 内失效产物）。源目录 `E:\坠星之子` 不做任何写入。
