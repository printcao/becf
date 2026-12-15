# -*- coding: utf-8 -*-
"""坠星之子 village 图 → BECF 2D 场景生成器（幂等，可反复重跑）。

输入（项目内已有资产，均由其它脚本产出）：
  assets/world/terrain.png            7680x5376 地形整图（Godot 生成，像素/32 = 世界单位）
  assets/world/deco/deco_r{r}_c{c}.png  48 张 960x896 装饰烘焙块（8 列 × 6 行，已按 y 排序烘平）
  assets/world/trees.json             1002 棵树（含 top_left/w/h/f，贴图 assets/world/objects/<t>.png）
  assets/world/collision.bin          240x168 整格实心掩码（1 字节/格，行优先，行 0 = 图顶）
  assets/chars/hero_adult.png         320x192 主角图集（10 列 4 行，cell 32x48）

输出：
  scenes/village.bscene   地形 + 48 装饰块 + 1002 棵树 + 落叶发射器 + 主角 + 跟随相机

坐标约定（全脚本唯一口径）：
  Godot 像素 (px, py_top) —— py_top 从图顶往下
  BECF  世界 (px/32, (5376-py_top)/32) —— y 向上，1 格 = 1 单位
"""
import json
import math
import os
import sys

PROJ = r"E:\becf\projects\坠星之子BECF"
TILE = 32
W_TILES, H_TILES = 240, 168
WORLD_PX_W, WORLD_PX_H = W_TILES * TILE, H_TILES * TILE

CHUNK_W, CHUNK_H = 960, 896          # 8 列 × 6 行
CHUNK_COLS, CHUNK_ROWS = 8, 6

SCENE_PATH = os.path.join(PROJ, "scenes", "village.bscene")

# 相机：视野 24 单位高（768 px），像素对齐，边界锁全图
CAM_ORTHO = 12.0
CAM_PPU = 32.0
CAM_FOLLOW_SMOOTH = 10.0

# 落叶发射器：只在出生点附近铺，避免 1002 个发射器把帧时间吃掉
EMITTER_RADIUS = 34.0
EMITTER_CAP = 12


def wx(px):
    return px / TILE


def wy(py_top):
    return (WORLD_PX_H - py_top) / TILE


def load_collision():
    path = os.path.join(PROJ, "assets", "world", "collision.bin")
    data = open(path, "rb").read()
    if len(data) != W_TILES * H_TILES:
        sys.exit(f"collision.bin 长度 {len(data)} != {W_TILES * H_TILES}")
    return data


def solid_at(coll, col, row):
    if col < 0 or row < 0 or col >= W_TILES or row >= H_TILES:
        return True
    return coll[row * W_TILES + col] != 0


def deco_density():
    """每格装饰覆盖率（0..1）：用 48 张烘焙块的 alpha 粗采样，用来找"村子"在哪。"""
    from PIL import Image

    dens = [0.0] * (W_TILES * H_TILES)
    step = 4
    for r in range(CHUNK_ROWS):
        for c in range(CHUNK_COLS):
            p = os.path.join(PROJ, "assets", "world", "deco", f"deco_r{r}_c{c}.png")
            im = Image.open(p).convert("RGBA")
            a = im.getchannel("A")
            px = a.load()
            base_col = c * CHUNK_W // TILE
            base_row = r * CHUNK_H // TILE
            for y in range(0, CHUNK_H, step):
                row = base_row + y // TILE
                for x in range(0, CHUNK_W, step):
                    if px[x, y] > 8:
                        col = base_col + x // TILE
                        idx = row * W_TILES + col
                        dens[idx] += 1.0
    norm = (TILE / step) * (TILE / step)
    return [min(1.0, d / norm) for d in dens]


def pick_spawn(coll, dens, trees):
    """在"装饰密、可通行、附近没有树"的格子里挑出生点（并保证镜像行也通行）。"""
    tree_cells = set()
    for t in trees:
        tx = t["top_left"][0] + t["w"] / 2
        ty = t["top_left"][1] + t["h"] / 2
        tree_cells.add((int(tx // TILE), int(ty // TILE)))

    best = None
    for row in range(2, H_TILES - 2):
        for col in range(2, W_TILES - 2):
            if solid_at(coll, col, row):
                continue
            # 引擎侧 y 翻转若与这里不一致，镜像格也通行才绝对安全
            if solid_at(coll, col, H_TILES - 1 - row):
                continue
            if any((col + dx, row + dy) in tree_cells
                   for dx in (-1, 0, 1) for dy in (-1, 0, 1)):
                continue
            # 12 格半径内的装饰密度
            s = 0.0
            for dy in range(-12, 13, 2):
                for dx in range(-12, 13, 2):
                    cc, rr = col + dx, row + dy
                    if 0 <= cc < W_TILES and 0 <= rr < H_TILES:
                        s += dens[rr * W_TILES + cc]
            if best is None or s > best[0]:
                best = (s, col, row)
    if best is None:
        sys.exit("找不到可通行且镜像也通行的出生格")
    return best[2], best[1], best[0]


def main():
    trees = json.load(open(os.path.join(PROJ, "assets", "world", "trees.json"), encoding="utf-8"))
    coll = load_collision()
    dens = deco_density()
    row, col, score = pick_spawn(coll, dens, trees)
    spawn_x = col + 0.5
    spawn_y = H_TILES - row - 0.5

    lines = []
    add = lines.append
    add("# becf scene v1")
    add("scene village")
    add("sky mode solid top 0x2B3A55 horizon 0x2B3A55 bottom 0x1E2733 exposure 1")
    add("")
    add("# becf prefab v1")
    add('prefab "village"')

    nid = 0

    def node(name, kind, parent=None, comps=()):
        nonlocal nid
        my = nid
        nid += 1
        nm = f'"{name}"' if (" " in name or not name) else name
        add(f"node {my} {nm} kind {kind} parent {'-' if parent is None else parent}")
        for c in comps:
            add(f"component {my} {c}")
        return my

    def transform(px, py, z=0.0, yaw=0.0):
        return f"Transform pos {px:.4f},{py:.4f},{z:.4f}" + (f" yaw {yaw:.4f}" if yaw else "")

    root = node("Village", "Group")

    # ── 地形（整图一张；region 空 = 用整张贴图，PPU 32 → 240x168 单位）──
    node("Terrain", "Sprite", root, [
        "Transform pos 120,84,0",
        "Sprite texture assets/world/terrain.png pivot 0.5,0.5 pixels_per_unit 32 "
        "sorting_layer Background order -10",
    ])

    # ── 装饰烘焙块（48 张，互不重叠；order 高于地形、低于树）──
    deco_root = node("Deco", "Group", root)
    for r in range(CHUNK_ROWS):
        for c in range(CHUNK_COLS):
            cx = wx(c * CHUNK_W + CHUNK_W / 2)
            cy = wy(r * CHUNK_H + CHUNK_H / 2)
            node(f"deco_r{r}_c{c}", "Sprite", deco_root, [
                f"Transform pos {cx:.4f},{cy:.4f},0",
                f"Sprite texture assets/world/deco/deco_r{r}_c{c}.png pivot 0.5,0.5 "
                f"pixels_per_unit 32 sorting_layer Background order 0",
            ])

    # ── 树（1002 棵，y-sort 与主角同层）──
    tree_root = node("Trees", "Group", root)
    tree_centers = []
    for i, t in enumerate(trees):
        tl = t["top_left"]
        cx = wx(tl[0] + t["w"] / 2)
        cy = wy(tl[1] + t["h"] / 2)
        tree_centers.append((cx, cy, t))
        flip = " flip_x true" if t.get("f") else ""
        node(f"tree_{i:04d}", "Sprite", tree_root, [
            f"Transform pos {cx:.4f},{cy:.4f},0",
            f"Sprite texture assets/world/objects/{t['t']}.png pivot 0.5,0.5 "
            f"pixels_per_unit 32 sorting_layer Default order 0{flip}",
        ])

    # ── 落叶发射器（出生点最近的一批树，持续飘落）──
    near = sorted(tree_centers, key=lambda p: (p[0] - spawn_x) ** 2 + (p[1] - spawn_y) ** 2)
    picks = near[:EMITTER_CAP]
    fx_root = node("Leaves", "Group", root)
    for i, (cx, cy, t) in enumerate(picks):
        ex = cx
        ey = cy + min(2.2, t["h"] / TILE * 0.45)  # 抬到树冠高度
        # 发射半径按树冠宽度给（树宽 w 像素 → w/32 单位，取 35%）
        er = max(0.8, min(2.5, t["w"] / TILE * 0.35))
        node(f"leaf_fx_{i:02d}", "Group", fx_root, [
            f"Transform pos {ex:.4f},{ey:.4f},0",
            # 原版 FX 的落叶是白乘色 + 贴图自带颜色（World.gd `_leaves.color=1,1,1,0.85`），
            # 但源贴图 leaf.png 是**绿**叶子，铺在绿草地上等于隐形（实测肉眼不可见），
            # 所以这里换一张同形状的秋色贴图 leaf_autumn.png，乘色用纯白。
            "Particle main.looping true main.play_on_awake true main.start_lifetime 3.0,4.5 "
            "main.start_speed 0.5,1.8 main.start_size 0.45,0.75 main.start_color 0xFFFFFF "
            "main.gravity 0.09 main.max_particles 64 emission.rate_over_time 5 "
            f"shape.kind 0 shape.radius {er:.2f} "
            "vel.linear_rand 0.5,0.05,0 rot.initial 0,360 rot.angular -140,140 "
            "col.mode constant render.material assets/fx/leaf_autumn.png",
        ])

    # ── 主角 ──
    hero = node("player", "Sprite", root, [
        f"Transform pos {spawn_x:.4f},{spawn_y:.4f},0",
        "Sprite texture assets/chars/hero_adult.png cell_w 32 cell_h 48 columns 10 rows 4 "
        "frame 0 pivot 0.5,0.0208 pixels_per_unit 32 sorting_layer Default order 0",
        "Script event update path scripts/player_topdown.lua",
    ])

    # ── 相机（正交 + 跟随 + 边界 + 像素对齐）──
    node("Main Camera", "Camera", root, [
        f"Transform pos {spawn_x:.4f},{spawn_y:.4f},-10 yaw 3.1416",
        f"Camera main true projection Orthographic ortho_size {CAM_ORTHO} near 0.1 far 1000 "
        f"follow player follow_smooth {CAM_FOLLOW_SMOOTH} "
        f"bounds_min_x 0 bounds_min_y 0 bounds_max_x {W_TILES} bounds_max_y {H_TILES} "
        f"pixel_perfect true pixels_per_unit {CAM_PPU}",
    ])

    text = "\n".join(lines) + "\n"
    os.makedirs(os.path.dirname(SCENE_PATH), exist_ok=True)
    with open(SCENE_PATH, "w", encoding="utf-8", newline="\n") as f:
        f.write(text)

    # 出生点同步写回脚本（脚本里 SPAWN_X/SPAWN_Y 是兜底，真实位置由场景 Transform 决定）
    print(f"[gen] tree={len(trees)} deco={CHUNK_ROWS * CHUNK_COLS} fx={len(picks)} "
          f"entities={nid}")
    print(f"[gen] spawn tile=({col},{row}) world=({spawn_x:.2f},{spawn_y:.2f}) "
          f"density_score={score:.1f}")
    print(f"[gen] scene -> {SCENE_PATH} ({len(text.encode('utf-8'))} B)")


if __name__ == "__main__":
    main()
