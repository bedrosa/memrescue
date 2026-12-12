#!/usr/bin/env python3
"""Lector mínimo e independiente de la estructura de un conjunto EWF-E01 (issue #97).

No comparte código con el lector de MemRescue (core/mr-image/src/ewf): sirve para describir el
corpus (secciones de cada segmento) y para situar las alteraciones de make_damaged.py. Se basa en la
documentación pública del formato EWF del proyecto libewf.

Uso: python3 -I ewf_layout.py <segmento1> [<segmento2> ...]   (imprime las secciones y las tablas)
"""
from __future__ import annotations

import struct
import sys
import zlib
from dataclasses import dataclass, field
from pathlib import Path

SIGNATURE = b"EVF\x09\x0d\x0a\xff\x00"
DESCRIPTOR = 76


@dataclass
class Section:
    kind: str
    offset: int
    next: int
    size: int


@dataclass
class Table:
    segment: int
    kind: str  # table o table2
    offset: int
    base: int
    entries: list[int]
    valid: bool
    area: tuple[int, int]


@dataclass
class Segment:
    path: Path
    number: int
    sections: list[Section] = field(default_factory=list)
    tables: list[Table] = field(default_factory=list)
    broken_at: int | None = None


def adler(b: bytes) -> int:
    return zlib.adler32(b) & 0xFFFFFFFF


def read_segment(path: Path, index: int) -> Segment:
    data = path.read_bytes()
    if data[:8] != SIGNATURE:
        raise ValueError(f"{path}: firma EVF ausente")
    seg = Segment(path, struct.unpack_from("<H", data, 9)[0])
    off = 13
    area = None
    while True:
        if off + DESCRIPTOR > len(data):
            seg.broken_at = off
            return seg
        d = data[off:off + DESCRIPTOR]
        if adler(d[:72]) != struct.unpack_from("<I", d, 72)[0]:
            seg.broken_at = off
            return seg
        kind = d[:16].split(b"\0", 1)[0].decode("ascii", "replace")
        nxt, size = struct.unpack_from("<QQ", d, 16)
        seg.sections.append(Section(kind, off, nxt, size))
        if kind in ("next", "done"):
            return seg
        if nxt <= off or nxt > len(data):
            seg.broken_at = off
            return seg
        if kind == "sectors":
            area = (off + DESCRIPTOR, nxt)
        elif kind in ("table", "table2") and area is not None:
            h = data[off + DESCRIPTOR:off + DESCRIPTOR + 24]
            count = struct.unpack_from("<I", h, 0)[0]
            base = struct.unpack_from("<Q", h, 8)[0]
            ok = adler(h[:20]) == struct.unpack_from("<I", h, 20)[0]
            start = off + DESCRIPTOR + 24
            raw = data[start:start + 4 * count]
            foot = data[start + 4 * count:start + 4 * count + 4]
            ok = ok and len(raw) == 4 * count and len(foot) == 4 and adler(raw) == struct.unpack("<I", foot)[0]
            entries = list(struct.unpack(f"<{count}I", raw)) if len(raw) == 4 * count else []
            seg.tables.append(Table(index, kind, off, base, entries, ok, area))
        off = nxt


def chunk_spans(table: Table) -> list[tuple[int, int, bool]]:
    """(inicio, fin, comprimido) de cada trozo de una tabla, en el fichero."""
    offs = [(table.base + (e & 0x7FFFFFFF), bool(e >> 31)) for e in table.entries]
    out = []
    for i, (o, c) in enumerate(offs):
        end = offs[i + 1][0] if i + 1 < len(offs) else table.area[1]
        out.append((o, end, c))
    return out


def main() -> int:
    for i, p in enumerate(sys.argv[1:]):
        seg = read_segment(Path(p), i)
        print(f"{p}: segmento {seg.number}, roto en {seg.broken_at}")
        for s in seg.sections:
            print(f"  {s.kind:<10} desplazamiento {s.offset:>10} siguiente {s.next:>10} tamaño {s.size}")
        for t in seg.tables:
            spans = chunk_spans(t)
            comp = sum(1 for s in spans if s[2])
            sizes = sorted({s[1] - s[0] for s in spans if not s[2]})
            print(f"  {t.kind} en {t.offset}: {len(t.entries)} entradas ({comp} comprimidas), base {t.base}, "
                  f"válida {t.valid}, zona {t.area}, tamaños sin comprimir {sizes[:4]}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
