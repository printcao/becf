#!/usr/bin/env python3
"""生成一个【单盒低模 GLB】供 Mesh LOD 距离切换验收（lod1 简模段）。

产物：单文件 GLB（glTF 2.0 二进制），1 mesh = 1 个 12 三角盒子（无骨骼、无动画）。
几何范围故意与 swingbot 不同（一个 0.9×0.9×0.9 的方块），方便肉眼/三角数区分。

用法：
    python tools/gen_lod_glb.py <out.glb>
    python tools/gen_lod_glb.py projects/3D资产验收/assets/models/swingbot_lod/swingbot_lod.glb
"""
import json
import struct
import sys


def box(x0, x1, y0, y1, z0, z1):
    faces = [
        ((0, 0, 1), [(x0, y0, z1), (x1, y0, z1), (x1, y1, z1), (x0, y1, z1)]),
        ((0, 0, -1), [(x1, y0, z0), (x0, y0, z0), (x0, y1, z0), (x1, y1, z0)]),
        ((1, 0, 0), [(x1, y0, z1), (x1, y0, z0), (x1, y1, z0), (x1, y1, z1)]),
        ((-1, 0, 0), [(x0, y0, z0), (x0, y0, z1), (x0, y1, z1), (x0, y1, z0)]),
        ((0, 1, 0), [(x0, y1, z1), (x1, y1, z1), (x1, y1, z0), (x0, y1, z0)]),
        ((0, -1, 0), [(x0, y0, z0), (x1, y0, z0), (x1, y0, z1), (x0, y0, z1)]),
    ]
    pos, nor, uv, idx = [], [], [], []
    for n, corners in faces:
        base = len(pos)
        for i, c in enumerate(corners):
            pos.append(c)
            nor.append(n)
            uv.append([(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)][i])
        idx.extend([base, base + 1, base + 2, base, base + 2, base + 3])
    return pos, nor, uv, idx


def build_glb():
    POS, NOR, UV, IDX = box(-0.45, 0.45, 0.0, 0.9, -0.45, 0.45)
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
    bv_nor = add_view(f32s([c for n in NOR for c in n]), 34962)
    bv_uv = add_view(f32s([c for u in UV for c in u]), 34962)
    bv_idx = add_view(b"".join(struct.pack("<H", i) for i in IDX), 34963)

    nv = len(POS)
    gltf = {
        "asset": {"version": "2.0", "generator": "becf-tools/gen_lod_glb.py"},
        "scene": 0,
        "scenes": [{"name": "LodBoxScene", "nodes": [0]}],
        "nodes": [{"name": "SwingBotLod1", "mesh": 0}],
        "meshes": [{
            "name": "SwingBotLod1",
            "primitives": [{
                "attributes": {"POSITION": 0, "NORMAL": 1, "TEXCOORD_0": 2},
                "indices": 3,
                "material": 0,
            }],
        }],
        "materials": [{
            "name": "lod_clay",
            "pbrMetallicRoughness": {
                "baseColorFactor": [0.85, 0.55, 0.35, 1.0],
                "metallicFactor": 0.0,
                "roughnessFactor": 0.85,
            },
        }],
        "accessors": [
            {"bufferView": bv_pos, "componentType": 5126, "count": nv, "type": "VEC3",
             "min": [-0.45, 0.0, -0.45], "max": [0.45, 0.9, 0.45]},
            {"bufferView": bv_nor, "componentType": 5126, "count": nv, "type": "VEC3"},
            {"bufferView": bv_uv, "componentType": 5126, "count": nv, "type": "VEC2"},
            {"bufferView": bv_idx, "componentType": 5123, "count": len(IDX), "type": "SCALAR"},
        ],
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
        print("用法：python tools/gen_lod_glb.py <out.glb>", file=sys.stderr)
        return 2
    data, nv, nt = build_glb()
    with open(sys.argv[1], "wb") as f:
        f.write(data)
    print(f"wrote {sys.argv[1]} ({len(data)} bytes, verts={nv}, tris={nt})")
    return 0


if __name__ == "__main__":
    sys.exit(main())