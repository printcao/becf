#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""dump_becflib.py —— 只读解析 BECFLIB1（.becflib），打印 manifest 与符号表。

布局（crates/becf-script/src/library.rs::encode_library）：
  magic 8 'BECFLIB1' | u32 abi | str name | str version | sha256[32] | u32 flags
  | u32 n_imports | str* | u32 n_symbols | (u8 kind, str name, str source_file, u32 line, u32 col, u32 index)*
  | u32 bytecode_len | bytecode
str = u32 len + utf8 bytes
"""
import sys
import struct
import hashlib

# crates/becf-script/src/library.rs: enum SymbolKind { Func = 1, Let = 2 }
KIND = {1: "func", 2: "let"}


def parse(path):
    b = open(path, "rb").read()
    if b[:8] != b"BECFLIB1":
        raise SystemExit(f"{path}: 不是 BECFLIB1（magic={b[:8]!r}）")
    at = 8

    def u32():
        nonlocal at
        v = struct.unpack_from("<I", b, at)[0]
        at += 4
        return v

    def s():
        nonlocal at
        n = u32()
        v = b[at:at + n].decode("utf-8", "replace")
        at += n
        return v

    abi = u32()
    name = s()
    version = s()
    sha = b[at:at + 32]
    at += 32
    flags = u32()
    imports = [s() for _ in range(u32())]
    syms = []
    for _ in range(u32()):
        kind = b[at]
        at += 1
        nm = s()
        src = s()
        line = u32()
        col = u32()
        idx = u32()
        syms.append((kind, nm, src, line, col, idx))
    bc_len = u32()
    bc_at = at
    ok_tail = (bc_at + bc_len) == len(b)
    return dict(path=path, size=len(b), abi=abi, name=name, version=version,
                sha=sha.hex(), flags=flags, imports=imports, symbols=syms,
                bytecode=bc_len, tail_ok=ok_tail)


def main():
    if len(sys.argv) < 2:
        raise SystemExit("用法: python dump_becflib.py <a.becflib> [b.becflib ...]")
    rc = 0
    for p in sys.argv[1:]:
        try:
            d = parse(p)
        except SystemExit as e:
            print(e)
            rc = 1
            continue
        print(f"name={d['name']} version={d['version']} abi={d['abi']} flags={d['flags']} bytes={d['size']}")
        print(f"sha256(source)={d['sha']}  bytecode={d['bytecode']} B  尾部对齐={d['tail_ok']}")
        print(f"imports={d['imports']}")
        print(f"symbols={len(d['symbols'])}")
        for kind, nm, src, line, col, idx in d["symbols"]:
            print(f"  [{KIND.get(kind, kind)}] {nm:<28} idx={idx:2d} {src}:{line}:{col}")
        exp = sum(1 for k, *_ in d["symbols"] if k in (1, 3))
        print(f"  （export 类符号 func/const/var = {len(d['symbols']) - exp} ，data 类 = {exp}）")
    sys.exit(rc)


if __name__ == "__main__":
    main()
