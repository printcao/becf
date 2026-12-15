#!/usr/bin/env python3
"""生成一个【带动画的 GLB 测试资产】供 Animator → GPU 蒙皮接缝验收。

产物：单文件 GLB（glTF 2.0 二进制），包含
  * 1 个 mesh（3 个盒子：身体 + 左臂 + 右臂，共 72 顶点）
  * 1 个 skin（3 个关节：Root / ArmR / ArmL，带 inverseBindMatrices）
  * 1 个 animation clip：`wave`（2.0s，双臂绕 Z 轴交替摆动，LINEAR 四元数）

用法：
    python tools/gen_animated_glb.py <out.glb>
    python tools/gen_animated_glb.py projects/3D资产验收/assets/models/swingbot/swingbot.glb

不依赖任何第三方库（只用 struct/json）。
"""
import json
import math
import struct
import sys


def box(x0, x1, y0, y1, z0, z1, joint):
    """轴对齐盒 → (positions, normals, uvs, joints, weights, indices)。"""
    faces = [
        # (法线, 4 个角点)  顺序：左下、右下、右上、左上（逆时针朝外）
        ((0, 0, 1), [(x0, y0, z1), (x1, y0, z1), (x1, y1, z1), (x0, y1, z1)]),
        ((0, 0, -1), [(x1, y0, z0), (x0, y0, z0), (x0, y1, z0), (x1, y1, z0)]),
        ((1, 0, 0), [(x1, y0, z1), (x1, y0, z0), (x1, y1, z0), (x1, y1, z1)]),
        ((-1, 0, 0), [(x0, y0, z0), (x0, y0, z1), (x0, y1, z1), (x0, y1, z0)]),
        ((0, 1, 0), [(x0, y1, z1), (x1, y1, z1), (x1, y1, z0), (x0, y1, z0)]),
        ((0, -1, 0), [(x0, y0, z0), (x1, y0, z0), (x1, y0, z1), (x0, y0, z1)]),
    ]
    pos, nor, uv, jnt, wgt, idx = [], [], [], [], [], []
    for n, corners in faces:
        base = len(pos)
        for i, c in enumerate(corners):
            pos.append(c)
            nor.append(n)
            uv.append([(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)][i])
            jnt.append([joint, 0, 0, 0])
            wgt.append([1.0, 0.0, 0.0, 0.0])
        idx.extend([base, base + 1, base + 2, base, base + 2, base + 3])
    return pos, nor, uv, jnt, wgt, idx


def mat4_translate(tx, ty, tz):
    """列主序 4x4 平移矩阵。"""
    return [
        1, 0, 0, 0,
        0, 1, 0, 0,
        0, 0, 1, 0,
        tx, ty, tz, 1,
    ]


def quat_z(deg):
    a = math.radians(deg) * 0.5
    return [0.0, 0.0, math.sin(a), math.cos(a)]


def build_glb():
    # ── 几何：身体(根关节) + 左右臂(关节 1/2)，右臂伸 +X，左臂伸 -X ──
    parts = [
        box(-0.35, 0.35, 0.0, 1.15, -0.18, 0.18, 0),   # 身体
        box(-0.24, 0.24, 1.15, 1.60, -0.18, 0.18, 0),  # 头
        box(0.35, 1.20, 0.90, 1.15, -0.12, 0.12, 1),   # 右臂（枢轴 0.35,1.025,0）
        box(-1.20, -0.35, 0.90, 1.15, -0.12, 0.12, 2), # 左臂（枢轴 -0.35,1.025,0）
    ]
    POS, NOR, UV, JNT, WGT, IDX = [], [], [], [], [], []
    for pos, nor, uv, jnt, wgt, idx in parts:
        base = len(POS)
        POS += pos
        NOR += nor
        UV += uv
        JNT += jnt
        WGT += wgt
        IDX += [i + base for i in idx]

    # ── 动画：wave（2.0s）──
    times = [0.0, 0.5, 1.0, 1.5, 2.0]
    arm_r_deg = [0.0, 55.0, 0.0, -35.0, 0.0]
    arm_l_deg = [0.0, -35.0, 0.0, 55.0, 0.0]
    Q_R = [q for d in arm_r_deg for q in quat_z(d)]
    Q_L = [q for d in arm_l_deg for q in quat_z(d)]

    # ── BIN 缓冲区拼装 ──
    bin_buf = bytearray()
    views = []

    def add_view(data: bytes, target=None):
        while len(bin_buf) % 4 != 0:
            bin_buf.append(0)
        off = len(bin_buf)
        bin_buf.extend(data)
        v = {"buffer": 0, "byteOffset": off, "byteLength": len(data)}
        if target is not None:
            v["target"] = target
        views.append(v)
        return len(views) - 1

    def f32s(vals):
        return b"".join(struct.pack("<f", float(v)) for v in vals)

    bv_pos = add_view(f32s([c for p in POS for c in p]), 34962)
    bv_nor = add_view(f32s([c for p in NOR for c in p]), 34962)
    bv_uv = add_view(f32s([c for p in UV for c in p]), 34962)
    bv_jnt = add_view(b"".join(struct.pack("<HHHH", *j) for j in JNT), 34962)
    bv_wgt = add_view(f32s([c for w in WGT for c in w]), 34962)
    bv_idx = add_view(b"".join(struct.pack("<H", i) for i in IDX), 34963)
    ibm = (
        mat4_translate(0.0, 0.0, 0.0)
        + mat4_translate(-0.35, -1.025, 0.0)
        + mat4_translate(0.35, -1.025, 0.0)
    )
    bv_ibm = add_view(f32s(ibm))
    bv_time = add_view(f32s(times))
    bv_qr = add_view(f32s(Q_R))
    bv_ql = add_view(f32s(Q_L))

    nv = len(POS)
    accessors = [
        {"bufferView": bv_pos, "componentType": 5126, "count": nv, "type": "VEC3",
         "min": [min(p[0] for p in POS), min(p[1] for p in POS), min(p[2] for p in POS)],
         "max": [max(p[0] for p in POS), max(p[1] for p in POS), max(p[2] for p in POS)]},
        {"bufferView": bv_nor, "componentType": 5126, "count": nv, "type": "VEC3"},
        {"bufferView": bv_uv, "componentType": 5126, "count": nv, "type": "VEC2"},
        {"bufferView": bv_jnt, "componentType": 5123, "count": nv, "type": "VEC4"},
        {"bufferView": bv_wgt, "componentType": 5126, "count": nv, "type": "VEC4"},
        {"bufferView": bv_idx, "componentType": 5123, "count": len(IDX), "type": "SCALAR"},
        {"bufferView": bv_ibm, "componentType": 5126, "count": 3, "type": "MAT4"},
        {"bufferView": bv_time, "componentType": 5126, "count": len(times), "type": "SCALAR",
         "min": [times[0]], "max": [times[-1]]},
        {"bufferView": bv_qr, "componentType": 5126, "count": len(times), "type": "VEC4"},
        {"bufferView": bv_ql, "componentType": 5126, "count": len(times), "type": "VEC4"},
    ]

    gltf = {
        "asset": {"version": "2.0", "generator": "becf-tools/gen_animated_glb.py"},
        "scene": 0,
        "scenes": [{"name": "SwingBotScene", "nodes": [0, 3]}],
        "nodes": [
            {"name": "Root", "children": [1, 2]},
            {"name": "ArmR", "translation": [0.35, 1.025, 0.0]},
            {"name": "ArmL", "translation": [-0.35, 1.025, 0.0]},
            {"name": "SwingBotMesh", "mesh": 0, "skin": 0},
        ],
        "meshes": [{
            "name": "SwingBot",
            "primitives": [{
                "attributes": {
                    "POSITION": 0, "NORMAL": 1, "TEXCOORD_0": 2,
                    "JOINTS_0": 3, "WEIGHTS_0": 4,
                },
                "indices": 5,
                "material": 0,
            }],
        }],
        "materials": [{
            "name": "bot_clay",
            "pbrMetallicRoughness": {
                "baseColorFactor": [0.85, 0.55, 0.35, 1.0],
                "metallicFactor": 0.0,
                "roughnessFactor": 0.85,
            },
        }],
        "skins": [{
            "name": "SwingBotSkin",
            "joints": [0, 1, 2],
            "skeleton": 0,
            "inverseBindMatrices": 6,
        }],
        "animations": [{
            "name": "wave",
            "channels": [
                {"sampler": 0, "target": {"node": 1, "path": "rotation"}},
                {"sampler": 1, "target": {"node": 2, "path": "rotation"}},
            ],
            "samplers": [
                {"input": 7, "output": 8, "interpolation": "LINEAR"},
                {"input": 7, "output": 9, "interpolation": "LINEAR"},
            ],
        }],
        "accessors": accessors,
        "bufferViews": views,
        "buffers": [{"byteLength": len(bin_buf)}],
    }

    json_bytes = json.dumps(gltf, ensure_ascii=False, separators=(",", ":")).encode("utf-8")
    while len(json_bytes) % 4 != 0:
        json_bytes += b" "
    while len(bin_buf) % 4 != 0:
        bin_buf.append(0)

    total = 12 + 8 + len(json_bytes) + 8 + len(bin_buf)
    out = bytearray()
    out += struct.pack("<4sII", b"glTF", 2, total)
    out += struct.pack("<I4s", len(json_bytes), b"JSON") + json_bytes
    out += struct.pack("<I4s", len(bin_buf), b"BIN\x00") + bytes(bin_buf)
    return bytes(out), nv, len(IDX) // 3


def main():
    if len(sys.argv) < 2:
        print("用法：python tools/gen_animated_glb.py <out.glb>", file=sys.stderr)
        return 2
    data, nv, nt = build_glb()
    with open(sys.argv[1], "wb") as f:
        f.write(data)
    print(f"wrote {sys.argv[1]} ({len(data)} bytes, verts={nv}, tris={nt}, joints=3, clips=[wave 2.0s])")
    return 0


if __name__ == "__main__":
    sys.exit(main())