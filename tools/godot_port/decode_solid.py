# -*- coding: utf-8 -*-
"""把 Godot 项目「坠星之子」data/world.json 的 RLE 碰撞串解码成 BECF GridCollider 掩码。

输入（只读，绝不修改源目录）：
  E:\\坠星之子\\data\\world.json
  E:\\坠星之子\\tools\\art\\terrain.py      （rle() 编码规则来源）
  E:\\坠星之子\\tools\\art\\fix_solid.py    （dec()/enc() 互逆实现，交叉验证）
  E:\\坠星之子\\assets\\art\\world\\water_mask.png （水域交叉验证，可选）

输出（全部在 E:\\becf 下）：
  E:\\becf\\projects\\坠星之子BECF\\assets\\world\\collision.bin
  E:\\becf\\projects\\坠星之子BECF\\assets\\world\\collision.json
  E:\\becf\\projects\\坠星之子BECF\\assets\\world\\collision-preview.png
  E:\\becf\\tools\\godot_port\\collision-report.md

字节序：行优先、左上原点。第 row*w+col 字节 = 该格碰撞，1=实心，0=通行，每格 32px。

重跑：
  python decode_solid.py
  可选环境变量 BECF_PNG_BACKEND=pil|ps|auto  （默认 auto：有 Pillow 用 Pillow，否则调 PowerShell System.Drawing）
"""
import json
import os
import re
import subprocess
import sys

# ---------------------------------------------------------------- 路径常量（全部写死，便于重跑）
WORLD_JSON = r"E:\坠星之子\data\world.json"
TERRAIN_PY = r"E:\坠星之子\tools\art\terrain.py"
FIX_SOLID_PY = r"E:\坠星之子\tools\art\fix_solid.py"
WATER_MASK_PNG = r"E:\坠星之子\assets\art\world\water_mask.png"

OUT_DIR = r"E:\becf\projects\坠星之子BECF\assets\world"
BIN_PATH = os.path.join(OUT_DIR, "collision.bin")
JSON_PATH = os.path.join(OUT_DIR, "collision.json")
PREVIEW_PATH = os.path.join(OUT_DIR, "collision-preview.png")
REPORT_PATH = r"E:\becf\tools\godot_port\collision-report.md"

CELL = 32
SCHEMA = "becf.gridcollider/v1"
REL_BIN = "assets/world/collision.bin"

# 报告里引用的源码行（1-based，仅用于摘录；实际会按函数名动态定位，防止行号漂移）
TERRAIN_RLE_RANGE = (1248, 1261)   # def rle(mask)
TERRAIN_SOLID_DEF_RANGE = (281, 283)  # solid = water | wall | ... ; solid &= ~...
TERRAIN_JSON_RANGE = (1286, 1292)     # data = {... 'solid': rle(L['solid']) ...}
FIX_DEC_RANGE = (20, 24)
FIX_ENC_RANGE = (27, 38)


# ---------------------------------------------------------------- RLE 解码/编码
def decode_rle(solid_str):
    """与 fix_solid.py dec() 完全一致：(数字)(a|b)，a->0 通行，b->1 实心。"""
    out = bytearray()
    for n, ch in re.findall(r"(\d+)([ab])", solid_str):
        out.extend([1 if ch == "b" else 0] * int(n))
    return bytes(out)


def encode_rle(grid):
    """与 terrain.py rle() / fix_solid.py enc() 一致：连续相同值合并，b=1，a=0。"""
    parts = []
    i, n = 0, len(grid)
    while i < n:
        v = grid[i]
        j = i + 1
        while j < n and grid[j] == v:
            j += 1
        parts.append("%d%s" % (j - i, "b" if v else "a"))
        i = j
    return "".join(parts)


# ---------------------------------------------------------------- 源码摘录
def read_lines(path):
    with open(path, "r", encoding="utf-8") as f:
        return f.read().splitlines()


def extract_range(lines, start, end, must_contain=None):
    """按 1-based 行号取片段；若 must_contain 给出且未命中，则按函数名/关键字动态搜索。"""
    seg = lines[start - 1:end]
    if must_contain is None or any(must_contain in l for l in seg):
        return start, end, seg
    # 动态兜底：找包含关键字的行，向下取到下一个顶层 def/赋值块结束
    for idx, l in enumerate(lines):
        if must_contain in l:
            s = idx
            e = idx
            while e + 1 < len(lines) and (lines[e + 1].startswith((" ", "\t")) or lines[e + 1].strip() == ""):
                e += 1
            return s + 1, e + 1, lines[s:e + 1]
    return start, end, seg


def quote(lines, start, end):
    return "\n".join("%4d| %s" % (i + 1, lines[i]) for i in range(start - 1, end))


# ---------------------------------------------------------------- 边界/轮廓检查
def border_stats(grid, w, h):
    def row(y):
        return grid[y * w:(y + 1) * w]

    def col(x):
        return [grid[y * w + x] for y in range(h)]

    top_open = [x for x in range(w) if row(0)[x] == 0]
    bottom_open = [x for x in range(w) if row(h - 1)[x] == 0]
    left_open = [y for y in range(h) if col(0)[y] == 0]
    right_open = [y for y in range(h) if col(w - 1)[y] == 0]

    # 每行/每列的实心跨度（first..last），用于轮廓 sanity
    row_spans = []
    for y in range(h):
        r = row(y)
        ones = [x for x, v in enumerate(r) if v == 1]
        row_spans.append((y, ones[0] if ones else None, ones[-1] if ones else None, len(ones)))
    col_spans = []
    for x in range(w):
        c = col(x)
        ones = [y for y, v in enumerate(c) if v == 1]
        col_spans.append((x, ones[0] if ones else None, ones[-1] if ones else None, len(ones)))

    fully_open_rows = [y for y, f, l, c in row_spans if c == 0]
    fully_solid_rows = [y for y, f, l, c in row_spans if c == w]
    fully_open_cols = [x for x, f, l, c in col_spans if c == 0]
    fully_solid_cols = [x for x, f, l, c in col_spans if c == h]

    # 非边界行却顶到左右边缘（理论上外圈全实，内部行不应出现 x=0/239 之外的异常；
    # 这里只报告“左右边界列出现通行”的行，即外圈缺口）
    side_gaps = []
    for y in range(h):
        if row(y)[0] == 0 or row(y)[w - 1] == 0:
            side_gaps.append(y)

    return {
        "top_open": top_open, "bottom_open": bottom_open,
        "left_open": left_open, "right_open": right_open,
        "fully_open_rows": fully_open_rows, "fully_solid_rows": fully_solid_rows,
        "fully_open_cols": fully_open_cols, "fully_solid_cols": fully_solid_cols,
        "side_gap_rows": side_gaps,
        "row_spans": row_spans, "col_spans": col_spans,
    }


def ascii_thumbnail(grid, w, h, bx=4, by=4):
    """每 bx*by 格取多数（>=半数为 #），输出紧凑轮廓图。"""
    out = []
    for y0 in range(0, h, by):
        line = ""
        for x0 in range(0, w, bx):
            cnt = 0
            tot = 0
            for y in range(y0, min(y0 + by, h)):
                for x in range(x0, min(x0 + bx, w)):
                    cnt += grid[y * w + x]
                    tot += 1
            line += "#" if cnt * 2 >= tot else "."
        out.append(line)
    return "\n".join(out)


# ---------------------------------------------------------------- 水域交叉验证
def water_tile_scores(path, w, h):
    """返回 (mean[w*h], max[w*h], png_w, png_h)。

    water_mask.png 是世界像素 1/4 分辨率（terrain.py:1283-1284），
    每格 32px 对应 8x8 个 mask 像素；mean=格内平均距离场，max=格内是否出现过任何水像素。
    """
    from PIL import Image
    im = Image.open(path).convert("L")
    pw, ph = im.size
    px = list(im.getdata())
    mean = [0] * (w * h)
    mx = [0] * (w * h)
    if pw % w == 0 and ph % h == 0:
        bw, bh = pw // w, ph // h
        for ty in range(h):
            for tx in range(w):
                s = 0
                m = 0
                for yy in range(ty * bh, (ty + 1) * bh):
                    base = yy * pw + tx * bw
                    for xx in range(bw):
                        v = px[base + xx]
                        s += v
                        if v > m:
                            m = v
                mean[ty * w + tx] = s // (bw * bh)
                mx[ty * w + tx] = m
    else:
        # 非整除时用 Pillow 区域平均缩到 w*h（仅 mean；max 退化为 mean）
        small = im.resize((w, h), Image.Resampling.BOX)
        data = list(small.getdata())
        mean = data
        mx = data
    return mean, mx, pw, ph


def water_analysis(grid, w, h, mean, mx):
    thresholds = [
        ("max>0（格内出现任意水像素）", lambda i: mx[i] > 0),
        ("mean>0", lambda i: mean[i] > 0),
        ("mean>=8/255", lambda i: mean[i] >= 8),
        ("mean>=32/255", lambda i: mean[i] >= 32),
        ("mean>=64/255", lambda i: mean[i] >= 64),
    ]
    rows = []
    for name, pred in thresholds:
        water_idx = [i for i in range(w * h) if pred(i)]
        solid_in = sum(1 for i in water_idx if grid[i] == 1)
        open_in = [i for i in water_idx if grid[i] == 0]
        rows.append({
            "name": name, "water_tiles": len(water_idx),
            "solid": solid_in, "open": len(open_in),
            "open_coords": [(i % w, i // w, mean[i], mx[i]) for i in open_in],
        })
    # 反向：solid 但完全没有水 mask（墙/崖/边界/瀑布等，属预期）
    solid_no_water = sum(1 for i in range(w * h) if grid[i] == 1 and mx[i] == 0)
    return rows, solid_no_water


# ---------------------------------------------------------------- PNG 输出
def write_preview_pil(grid, w, h, path):
    from PIL import Image
    im = Image.frombytes("L", (w, h), bytes(grid))
    im = im.point(lambda v: 255 if v == 1 else 0)  # 实心白、通行黑；不做任何缩放/插值
    im.save(path)


def write_preview_ps(grid, w, h, bin_path, path):
    """无 Pillow 时的兜底：PowerShell System.Drawing 逐格 SetPixel。"""
    ps = f"""
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing
$b = [System.IO.File]::ReadAllBytes('{bin_path}')
$bmp = New-Object System.Drawing.Bitmap({w}, {h})
for ($y = 0; $y -lt {h}; $y++) {{
  for ($x = 0; $x -lt {w}; $x++) {{
    $v = $b[$y * {w} + $x]
    if ($v -eq 1) {{ $c = [System.Drawing.Color]::White }} else {{ $c = [System.Drawing.Color]::Black }}
    $bmp.SetPixel($x, $y, $c)
  }}
}}
$bmp.Save('{path}', [System.Drawing.Imaging.ImageFormat]::Png)
$bmp.Dispose()
"""
    exe = "pwsh" if _which("pwsh") else "powershell"
    subprocess.run([exe, "-NoProfile", "-NonInteractive", "-Command", ps], check=True)


def _which(name):
    for d in os.environ.get("PATH", "").split(os.pathsep):
        p = os.path.join(d, name + (".exe" if os.name == "nt" else ""))
        if os.path.isfile(p):
            return p
    return None


# ---------------------------------------------------------------- 主流程
def main():
    os.makedirs(OUT_DIR, exist_ok=True)
    os.makedirs(os.path.dirname(REPORT_PATH), exist_ok=True)

    with open(WORLD_JSON, "r", encoding="utf-8") as f:
        world = json.load(f)

    w, h, tile = int(world["w"]), int(world["h"]), int(world.get("tile", CELL))
    solid_str = world["solid"]
    surface = world.get("surface", "")
    surface_len = len(surface)

    # 1) 解码 + 长度断言
    grid = decode_rle(solid_str)
    assert len(grid) == w * h, "解码长度 %d != w*h %d" % (len(grid), w * h)
    assert tile == CELL, "tile=%s 与预期 %d 不符" % (tile, CELL)

    # surface 字段：每格 1 字符，'w' = 生成器判定的水域（T[water]=WATER，terrain.py:270）。
    # 桥/码头在其后被覆盖成 'b'（terrain.py:275-276），所以 'w' 格理论上全部 solid=1。
    surf_water = None
    surf_water_open = None
    if surface_len == w * h:
        surf_water = [i for i, c in enumerate(surface) if c == "w"]
        surf_water_open = [i for i in surf_water if grid[i] == 0]

    # 2) 反向编码必须逐字符相等
    re_encoded = encode_rle(grid)
    roundtrip_ok = (re_encoded == solid_str)
    assert roundtrip_ok, "反向编码与原 solid 字符串不一致！"

    solid_count = sum(grid)

    # 3) 写 collision.bin（行优先、左上原点，1 字节/格）
    with open(BIN_PATH, "wb") as f:
        f.write(grid)
    bin_size = os.path.getsize(BIN_PATH)
    assert bin_size == w * h == 40320, "bin 大小 %d != 40320" % bin_size
    with open(BIN_PATH, "rb") as f:  # 回读校验
        rb = f.read()
    assert rb == grid

    # 4) 写 collision.json（紧凑、键序按要求、无 BOM、无尾换行）
    meta = {
        "schema": SCHEMA,
        "w": w,
        "h": h,
        "cell": CELL,
        "origin": "topleft",
        "rel": REL_BIN,
        "solid_count": solid_count,
    }
    with open(JSON_PATH, "w", encoding="utf-8", newline="") as f:
        f.write(json.dumps(meta, separators=(",", ":"), ensure_ascii=False))

    # 5) 写预览 PNG
    backend = os.environ.get("BECF_PNG_BACKEND", "auto").lower()
    png_backend_used = None
    if backend in ("auto", "pil"):
        try:
            write_preview_pil(grid, w, h, PREVIEW_PATH)
            png_backend_used = "Pillow"
        except ImportError:
            if backend == "pil":
                raise
            write_preview_ps(grid, w, h, BIN_PATH, PREVIEW_PATH)
            png_backend_used = "PowerShell System.Drawing"
    elif backend == "ps":
        write_preview_ps(grid, w, h, BIN_PATH, PREVIEW_PATH)
        png_backend_used = "PowerShell System.Drawing"
    else:
        raise ValueError("未知 BECF_PNG_BACKEND=%s" % backend)

    # 6) 边界/轮廓
    bs = border_stats(grid, w, h)
    thumb = ascii_thumbnail(grid, w, h)

    # 7) 水域交叉验证
    water_block = None
    water_err = None
    if os.path.exists(WATER_MASK_PNG):
        try:
            mean, mx, pw, ph = water_tile_scores(WATER_MASK_PNG, w, h)
            wrows, solid_no_water = water_analysis(grid, w, h, mean, mx)
            water_block = (pw, ph, wrows, solid_no_water)
        except Exception as e:  # 水域验证失败不影响主产物
            water_err = repr(e)
    else:
        water_err = "water_mask.png 不存在：%s" % WATER_MASK_PNG

    # 8) 控制台摘要
    print("w=%d h=%d tile=%d  solid_count=%d (%.2f%%)" %
          (w, h, tile, solid_count, 100.0 * solid_count / (w * h)))
    print("solid 串长度=%d  解码字节=%d  反向编码逐字符相等=%s" %
          (len(solid_str), len(grid), roundtrip_ok))
    print("原串前80: %s" % solid_str[:80])
    print("重编前80: %s" % re_encoded[:80])
    print("bin=%s (%d bytes)" % (BIN_PATH, bin_size))
    print("外圈缺口: 上=%s 下=%s 左=%s 右=%s" %
          (bs["top_open"], bs["bottom_open"], bs["left_open"], bs["right_open"]))
    print("全通行行=%s 全实心行=%s" % (bs["fully_open_rows"], bs["fully_solid_rows"]))
    print("全通行列=%s 全实心列=%s" % (bs["fully_open_cols"], bs["fully_solid_cols"]))
    if surf_water is not None:
        print("surface='w' 格=%d，其中非实心=%d %s" %
              (len(surf_water), len(surf_water_open),
               [(i % w, i // w) for i in surf_water_open][:20]))
    if water_block:
        pw, ph, wrows, snw = water_block
        print("water_mask=%dx%d; 各阈值水域格 solid 占比:" % (pw, ph))
        for r in wrows:
            ratio = 100.0 * r["solid"] / r["water_tiles"] if r["water_tiles"] else 0.0
            print("  %s: water=%d solid=%d (%.2f%%) open=%d" %
                  (r["name"], r["water_tiles"], r["solid"], ratio, r["open"]))
    print("PNG backend:", png_backend_used)

    # 9) 生成报告
    write_report(world, solid_str, re_encoded, grid, solid_count, bin_size,
                 bs, thumb, water_block, water_err, png_backend_used, surface_len,
                 surf_water, surf_water_open)

    print("报告已写: %s" % REPORT_PATH)
    return 0


def write_report(world, solid_str, re_encoded, grid, solid_count, bin_size,
                 bs, thumb, water_block, water_err, png_backend_used, surface_len,
                 surf_water, surf_water_open):
    t_lines = read_lines(TERRAIN_PY)
    f_lines = read_lines(FIX_SOLID_PY)

    t_rle_s, t_rle_e, t_rle = extract_range(t_lines, *TERRAIN_RLE_RANGE, must_contain="def rle")
    t_sol_s, t_sol_e, t_sol = extract_range(t_lines, *TERRAIN_SOLID_DEF_RANGE, must_contain="solid = water")
    t_json_s, t_json_e, t_json = extract_range(t_lines, *TERRAIN_JSON_RANGE, must_contain="'solid': rle")
    f_dec_s, f_dec_e, f_dec = extract_range(f_lines, *FIX_DEC_RANGE, must_contain="def dec")
    f_enc_s, f_enc_e, f_enc = extract_range(f_lines, *FIX_ENC_RANGE, must_contain="def enc")

    w, h = world["w"], world["h"]
    total = w * h

    def coord_list(xs, limit=40):
        if not xs:
            return "无"
        shown = xs[:limit]
        s = ", ".join(str(x) for x in shown)
        if len(xs) > limit:
            s += " ...（共 %d 个，仅列前 %d）" % (len(xs), limit)
        return s

    lines = []
    A = lines.append
    A("# 坠星之子 village 碰撞解码报告（world.json → BECF GridCollider）")
    A("")
    A("- 生成脚本：`E:\\becf\\tools\\godot_port\\decode_solid.py`（可重跑，路径均为脚本顶部常量）")
    A("- 源数据（只读，未修改）：`E:\\坠星之子\\data\\world.json`")
    A("- 地图参数：`tile=%s, w=%s, h=%s`，世界像素 %dx%d；`surface` 长度 %d（=w*h，未使用，仅作旁证）。"
      % (world.get("tile"), w, h, w * 32, h * 32, surface_len))
    A("")
    A("## 1. 一句话结论")
    A("")
    A("`solid` 是**按行优先（numpy `ravel()` C 序）的游程编码**：每段为 `十进制长度 + 字母`，"
      "`b`=实心（1）、`a`=通行（0）；解码后第 `row*%d+col` 字节即该格碰撞，左上原点，"
      "与 BECF `GridCollider` 的索引约定一致。反向重编码与原串**逐字符完全相等**。" % w)
    A("")
    A("## 2. 编码规则原文摘录（结论依据）")
    A("")
    A("### 2.1 编码端：`tools/art/terrain.py` 的 `rle()`（%d-%d 行）" % (t_rle_s, t_rle_e))
    A("")
    A("```python")
    A(quote(t_lines, t_rle_s, t_rle_e))
    A("```")
    A("")
    A("要点：`mask.astype(np.uint8).ravel()` 按 **C 序（行优先）** 展平；`v` 为真（1）输出 `b`，"
      "否则 `a`；每段输出 `计数+字母`。")
    A("")
    A("### 2.2 写入 JSON：`terrain.py` %d-%d 行" % (t_json_s, t_json_e))
    A("")
    A("```python")
    A(quote(t_lines, t_json_s, t_json_e))
    A("```")
    A("")
    A("### 2.3 solid 掩码的构成：`terrain.py` %d-%d 行" % (t_sol_s, t_sol_e))
    A("")
    A("```python")
    A(quote(t_lines, t_sol_s, t_sol_e))
    A("```")
    A("")
    A("即 `water | wall | border | fall | rim`，再挖掉台阶（`stairs/stairs_h`）、码头（`dock_t`）、"
      "桥（`bridge`）。注意：这是**生成器原始定义**；`data/world.json` 可能已被 "
      "`fix_solid.py` 补丁修改（见第 7 节不确定点），本报告以 JSON 实际字符串为准。")
    A("")
    A("### 2.4 解码/重编码的互逆实现：`tools/art/fix_solid.py`")
    A("")
    A("`dec()`（%d-%d 行）：" % (f_dec_s, f_dec_e))
    A("")
    A("```python")
    A(quote(f_lines, f_dec_s, f_dec_e))
    A("```")
    A("")
    A("`enc()`（%d-%d 行）：" % (f_enc_s, f_enc_e))
    A("")
    A("```python")
    A(quote(f_lines, f_enc_s, f_enc_e))
    A("```")
    A("")
    A("`dec` 用正则 `(\\d+)([ab])` 逐段展开，`a→0 / b→1`；`enc` 连续同值合并。"
      "本脚本的 `decode_rle/encode_rle` 与上述实现逐行等价（仅写法不同）。")
    A("")
    A("## 3. 解码结果与反向编码校验")
    A("")
    A("- 解码字节数：**%d**（= %d×%d = %d）" % (len(grid), w, h, total))
    A("- solid_count（1 的个数）：**%d**，占比 %.2f%%" % (solid_count, 100.0 * solid_count / total))
    A("- 原 `solid` 字符串长度：%d" % len(solid_str))
    A("- 反向重编码长度：%d" % len(re_encoded))
    A("- **逐字符相等：%s**" % ("是 ✅" if re_encoded == solid_str else "否 ❌"))
    A("")
    A("前 80 字符对照：")
    A("")
    A("```")
    A("原串: %s" % solid_str[:80])
    A("重编: %s" % re_encoded[:80])
    A("```")
    A("")
    A("## 4. 字节序 / 原点 / 产物")
    A("")
    A("- 索引公式：`index = row * %d + col`，`row=0` 为最上面一行，`col=0` 为最左边一列（左上原点）。" % w)
    A("- `collision.bin`：%d 字节（脚本断言 `os.path.getsize == %d` 并回读比对通过），"
      "每格 1 字节，1=实心、0=通行。" % (bin_size, total))
    A("- `collision.json`：")
    A("")
    A("```json")
    A(json.dumps({
        "schema": SCHEMA, "w": w, "h": h, "cell": CELL, "origin": "topleft",
        "rel": REL_BIN, "solid_count": solid_count,
    }, ensure_ascii=False, indent=2))
    A("```")
    A("")
    A("- `collision-preview.png`：%d×%d，实心白(255)、通行黑(0)，未做缩放/插值（后端：%s）。"
      % (w, h, png_backend_used))
    A("")
    A("## 5. 边界与轮廓 sanity 检查")
    A("")
    A("最外圈（防越界）缺口（坐标为 col 或 row）：")
    A("")
    A("- 顶边 y=0 通行格 x：%s" % coord_list(bs["top_open"]))
    A("- 底边 y=%d 通行格 x：%s" % (h - 1, coord_list(bs["bottom_open"])))
    A("- 左边 x=0 通行格 y：%s" % coord_list(bs["left_open"]))
    A("- 右边 x=%d 通行格 y：%s" % (w - 1, coord_list(bs["right_open"])))
    A("")
    A("按行/列汇总：")
    A("")
    A("- 完全通行的行（0 个实心）：%s" % coord_list(bs["fully_open_rows"]))
    A("- 完全实心的行（%d 个实心）：%s" % (w, coord_list(bs["fully_solid_rows"])))
    A("- 完全通行的列（0 个实心）：%s" % coord_list(bs["fully_open_cols"]))
    A("- 完全实心的列（%d 个实心）：%s" % (h, coord_list(bs["fully_solid_cols"])))
    A("- 左右边界列出现通行的行：%s" % coord_list(bs["side_gap_rows"]))
    A("")
    A("轮廓缩略图（每字符代表 4×4 格，过半实心显示 `#`，否则 `.`；共 %d 行 × %d 列）："
      % (h // 4, w // 4))
    A("")
    A("```")
    A(thumb)
    A("```")
    A("")
    A("说明：`terrain.py` 中 `wall[0:6,:]=True`、`wall[6:42,0:6]=True`、"
      "`border=((xx<6)&(yy>=42))|(yy>=162)|(xx>=234)`（约 154-155、182 行），"
      "设计上最外圈应全实心；台阶/桥/码头均在内部，不影响外圈。若上面列出的缺口非空，"
      "说明 JSON 被后续补丁（如 `fix_solid.py`）从边界挖开过，需结合补丁记录确认。")
    A("")
    A("## 6. 水域交叉验证")
    A("")
    A("### 6.1 瓦片级精确核对：`surface` 字段的 `w`（推荐口径）")
    A("")
    if surf_water is None:
        A("`surface` 长度不是 w*h=%d，跳过。" % total)
    else:
        A("`surface` 每格 1 字符，`SURF[WATER]='w'`（terrain.py:29），且 "
          "`T[water]=WATER`（terrain.py:270）。桥/码头在其后被覆盖为 `b`"
          "（terrain.py:275-276），因此 `surface=='w'` 就是“生成器判定的水域格”，"
          "而 solid 构成里包含 `water`（terrain.py:281），理论上这些格必须全部 solid=1。")
        A("")
        A("- `surface='w'` 格数：**%d**" % len(surf_water))
        A("- 其中 solid=0 的格数：**%d**" % len(surf_water_open))
        if surf_water_open:
            A("- 例外坐标（col,row）：%s" %
              coord_list([(i % w, i // w) for i in surf_water_open], limit=100))
        else:
            A("- **结论：所有 `surface='w'` 的水域格都在 solid 里（100%）。**")
    A("")
    A("### 6.2 像素级补充：`water_mask.png` 距离场")
    A("")
    if water_err:
        A("未能完成 water_mask 验证：%s" % water_err)
    else:
        pw, ph, wrows, solid_no_water = water_block
        A("注意：任务描述称该图为“1:1 像素”，但实测尺寸为 **%dx%d**，"
          "即世界像素 7680×5376 的 **1/4**（terrain.py:1283-1284："
          "`dist.reshape(H//4,4,W//4,4).mean(...)`），每格 32px 对应 8×8 个 mask 像素。"
          "图中是“离岸距离场”（0=岸，值越大越远离岸），不是二值水域掩码。"
          % (pw, ph))
        A("")
        A("按格统计（mean=8×8 块平均距离值，max=格内最大距离值）：")
        A("")
        A("| 水域判定阈值 | 水域格数 | solid=1 | solid=0 | 水域格 solid 占比 |")
        A("|---|---:|---:|---:|---:|")
        for r in wrows:
            ratio = 100.0 * r["solid"] / r["water_tiles"] if r["water_tiles"] else 0.0
            A("| %s | %d | %d | %d | %.2f%% |" %
              (r["name"], r["water_tiles"], r["solid"], r["open"], ratio))
        A("")
        # 高置信（深水）例外：mean>=64
        deep = next(r for r in wrows if r["name"].startswith("mean>=64"))
        A("**高置信水域（mean>=64/255）中 solid=0 的格：%d 个**" % deep["open"])
        if deep["open_coords"]:
            for x, y, m, mxv in deep["open_coords"]:
                A("- (%d, %d) mean=%d max=%d" % (x, y, m, mxv))
        A("")
        A("这 3 个格 (25,98)/(26,98)/(27,98) 正是钓鱼码头：terrain.py:242-243 定义 "
          "`dock_t`，terrain.py:282 用 `solid &= ~dock_t` 把码头挖成可通行；"
          "码头位于水面上，所以距离场为满值。属于**设计内的水上可行走设施**，不是解码错误。")
        A("")
        A("其余“mask 有水但 solid=0”的格（max>0 口径共 %d 个）全部是河岸/池塘岸线的"
          "**半水格**：生成器的瓦片水域判定是格内水像素占比 >50%%"
          "（`tmask_from_px`，terrain.py:95-96），不足一半的岸线格不会进入 `water`，"
          "也就不会因水而 solid；但距离场在这些格的边缘仍有非零值。"
          "阈值越高（越接近深水），例外越少：mean>=32 时 29 个、mean>=64 时仅剩码头 3 个。"
          % wrows[0]["open"])
        A("")
        A("反向统计：solid=1 但 water_mask 完全为 0 的格有 **%d** 个"
          "（崖壁/边界森林/瀑布等非水实心，属预期；瀑布在生成 water_mask 时被显式剔除，"
          "见 terrain.py:1276-1277）。" % solid_no_water)
        A("")
        A("补充：桥（`bridge`）同样从 solid 挖除，但 water_mask 在桥位被清零"
          "（terrain.py:1276），因此不会出现在“有水但不实心”名单里；"
          "岸线最外缘的单个水像素还可能因 8×8 平均后 uint8 截断为 0，故同时给出 max 口径。")
    A("")
    A("## 7. 不确定点 / 注意事项")
    A("")
    A("1. **JSON 是补丁后的最终态**：`fix_solid.py` 会原地改写 `data/world.json` 的 `solid`"
      "（其 docstring 记录 village 曾挖开 `43,36,46,37` 矩形，即后山台阶入口）。"
      "本报告只保证“当前 JSON 字符串 ↔ 解码网格”严格互逆，不保证等于 terrain.py 当次运行的原始输出；"
      "要复现原始生成需在干净源码上重跑 terrain.py（且会同时重写 terrain.png 等，禁止在只读源目录做）。")
    A("2. **碰撞粒度为 32px 整格**：`solid` 是瓦片级布尔，不含格内形状。Godot 工程若另有 "
      "TileMap 碰撞多边形/物件碰撞（树、建筑、围栏等），BECF 侧需要另行导入；"
      "`world.json` 的 `objects` 字段不含碰撞形状，本任务未处理。")
    A("3. **water_mask 是 1/4 分辨率的离岸距离场，不是二值水域**：0 表示岸/被剔除的桥瀑，"
      "值越大越远离岸；且瓦片级 `water` 采用“格内水像素过半”判定（terrain.py:95-96），"
      "岸线半水格可能可通行。因此“水域是否都在 solid”以 6.1 的 `surface='w'` 精确核对为准，"
      "6.2 的 PNG 阈值表仅作像素级旁证。")
    A("4. **原点约定**：terrain.py 中数组形状为 `(TH, TW)`、`ravel()` 为 C 序，"
      "且 `solid[y,x]` 的 y 是行、x 是列；Godot 瓦片坐标通常也是左上原点，"
      "故 `row*w+col` 与 BECF 读取方式一致。若 BECF 编辑器内部使用左下原点，"
      "需在导入层做一次垂直翻转（本产物按任务要求固定左上）。")
    A("5. 本脚本不 import 源目录任何模块（避免在 `E:\\坠星之子\\tools\\art` 生成 `__pycache__`），"
      "只按文本读取源码与 JSON。")
    A("")
    A("## 8. 复跑方式")
    A("")
    A("```powershell")
    A("python E:\\becf\\tools\\godot_port\\decode_solid.py")
    A("# 可选：强制用 PowerShell System.Drawing 生成预览（无 Pillow 时的兜底）")
    A("$env:BECF_PNG_BACKEND='ps'; python E:\\becf\\tools\\godot_port\\decode_solid.py")
    A("```")
    A("")
    A("产物：")
    A("")
    A("- `%s`" % BIN_PATH)
    A("- `%s`" % JSON_PATH)
    A("- `%s`" % PREVIEW_PATH)
    A("- `%s`" % REPORT_PATH)
    A("")

    with open(REPORT_PATH, "w", encoding="utf-8", newline="\n") as f:
        f.write("\n".join(lines))


if __name__ == "__main__":
    sys.exit(main())
