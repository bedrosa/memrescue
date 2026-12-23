#!/usr/bin/env python3
"""Comprobación independiente de un clonado contra su origen y un mapfile (#96, ADR-040).

Uso: python3 -I compare_images.py ORIGEN IMAGEN MAPFILE [--memrescue-fills]

Lee el mapfile con un analizador propio (sin código de MemRescue) y exige que cada bloque `+`
de IMAGEN sea idéntico a ORIGEN. Con --memrescue-fills exige además que los bloques `-` lleven
el relleno BAD! y los `*` y `/` el relleno SKIP (los de GNU ddrescue quedan con ceros o con lo
que hubiera). Sale con 1 si algo no cuadra.
"""
from __future__ import annotations

import sys


def num(s: str) -> int:
    if s.lower().startswith("0x"):
        return int(s, 16)
    if len(s) > 1 and s.startswith("0"):
        return int(s, 8)
    return int(s)


def strip_comment(line: str) -> str:
    """`#` al principio de la línea o tras un espacio en blanco empieza un comentario."""
    for i, c in enumerate(line):
        if c == "#" and (i == 0 or line[i - 1].isspace()):
            return line[:i]
    return line


def blocks(path: str) -> list[tuple[int, int, str]]:
    out: list[tuple[int, int, str]] = []
    seen_status = False
    for raw in open(path, encoding="utf-8"):
        line = strip_comment(raw).strip()
        if not line:
            continue
        if not seen_status:
            seen_status = True
            continue
        pos, size, st = line.split()
        out.append((num(pos), num(size), st))
    return out


def main() -> int:
    if len(sys.argv) < 4:
        print(__doc__)
        return 2
    src = open(sys.argv[1], "rb").read()
    img = open(sys.argv[2], "rb").read()
    fills = "--memrescue-fills" in sys.argv[4:]
    problems = 0
    checked = 0
    for pos, size, st in blocks(sys.argv[3]):
        got = img[pos:pos + size]
        if st == "+":
            want = src[pos:pos + size]
        elif fills and st == "-":
            want = (b"BAD!" * (size // 4 + 1))[:size]
        elif fills and st in "*/":
            want = (b"SKIP" * (size // 4 + 1))[:size]
        else:
            continue
        checked += size
        if got != want:
            problems += 1
            print(f"bloque 0x{pos:X} + 0x{size:X} ({st}) no coincide", file=sys.stderr)
    print(f"{sys.argv[2]}: {checked} bytes comprobados, {problems} bloques distintos")
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
