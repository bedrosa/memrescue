#!/usr/bin/env python3
"""Origen del oráculo de clonado (#96, ADR-040): imagen determinista y sectores ilegibles.

Uso: python3 -I make_source.py SALIDA

Escribe en SALIDA:
  source.img      16 MiB de contenido determinista (SHAKE-256 con semilla fija)
  bad.txt         sectores de 512 B que se simulan ilegibles, uno por línea, en orden; van en
                  grupos de 8 alineados (páginas de 4 KiB) para que la lectura con caché del
                  núcleo dé la misma granularidad que la lectura sector a sector
  dm-table.txt    tabla de device-mapper con LOOP en lugar del dispositivo loop: tramos linear
                  sobre la imagen y tramos error en los sectores de bad.txt
"""
from __future__ import annotations

import hashlib
import sys
from pathlib import Path

SECTOR = 512
SIZE = 16 * 1024 * 1024
# Grupos (primer sector, nº de sectores), múltiplos de 8: al principio, sueltos, una zona grande,
# dos grupos contiguos y al final.
BAD_GROUPS = [(0, 8), (1000, 8), (5000, 64), (12000, 8), (12008, 8), (20000, 256), (32760, 8)]


def main() -> int:
    out = Path(sys.argv[1])
    out.mkdir(parents=True, exist_ok=True)
    data = hashlib.shake_256(b"memrescue clone oracle v1").digest(SIZE)
    (out / "source.img").write_bytes(data)
    sectors = SIZE // SECTOR
    bad: list[int] = []
    for start, count in BAD_GROUPS:
        assert start % 8 == 0 and count % 8 == 0 and start + count <= sectors
        bad.extend(range(start, start + count))
    bad = sorted(set(bad))
    (out / "bad.txt").write_text("".join(f"{s}\n" for s in bad), encoding="ascii")
    table: list[str] = []
    pos = 0
    for s in bad:
        if s > pos:
            table.append(f"{pos} {s - pos} linear LOOP {pos}")
        table.append(f"{s} 1 error")
        pos = s + 1
    if pos < sectors:
        table.append(f"{pos} {sectors - pos} linear LOOP {pos}")
    # Fusiona los tramos error contiguos.
    merged: list[list] = []
    for line in table:
        f = line.split()
        if merged and f[2] == "error" and merged[-1][2] == "error":
            merged[-1][1] = str(int(merged[-1][1]) + int(f[1]))
        else:
            merged.append(f)
    (out / "dm-table.txt").write_text("".join(" ".join(f) + "\n" for f in merged), encoding="ascii")
    print(f"{out}: {sectors} sectores, {len(bad)} ilegibles, {len(merged)} tramos de device-mapper")
    return 0


if __name__ == "__main__":
    sys.exit(main())
