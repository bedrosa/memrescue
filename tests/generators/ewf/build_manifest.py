#!/usr/bin/env python3
"""Manifiesto del corpus EWF (issue #97): una sección por caso con la verdad que debe reproducir el
lector de MemRescue.

Uso: python3 -I -X utf8 build_manifest.py <directorio_del_corpus>

La verdad sale de las entradas deterministas (SHA-256, MD5 y SHA-1 del contenido) y de los
parámetros con que se llamó a ewfacquire; check_oracle.sh ya comprobó que ewfexport reproduce cada
entrada y que ewfverify acepta cada imagen. Formato: líneas «clave=valor» bajo «[caso]».
Añade al final las variantes dañadas (damaged/damaged.txt).
"""
from __future__ import annotations

import hashlib
import sys
from pathlib import Path


def main() -> int:
    out = Path(sys.argv[1]).resolve()
    lines = []
    for row in (out / "cases.txt").read_text(encoding="utf-8").splitlines():
        name, inp, fmt, level, spc, bps, seg, digest = row.split()
        data = (out / "inputs" / f"{inp}.raw").read_bytes()
        files = sorted(p.name for p in (out / "images" / name).iterdir())
        lines += [
            f"[{name}]",
            "kind=ok",
            f"input={inp}",
            f"files=" + ",".join(f"images/{name}/{f}" for f in files),
            f"format={fmt}",
            f"compression={level}",
            f"sectors_per_chunk={spc}",
            f"bytes_per_sector={bps}",
            f"segment_size={seg}",
            f"digest={digest}",
            f"media_size={len(data)}",
            f"sha256={hashlib.sha256(data).hexdigest()}",
            f"md5={hashlib.md5(data).hexdigest()}",
            f"sha1={hashlib.sha1(data).hexdigest()}",
            "case_number=Caso 97",
            f"evidence_number=Prueba {name}",
            "examiner=Examinador de prueba",
            "",
        ]
    damaged = out / "damaged" / "damaged.txt"
    if damaged.exists():
        lines.append(damaged.read_text(encoding="utf-8"))
    (out / "manifest.txt").write_text("\n".join(lines) + "\n", encoding="utf-8")
    print((out / "manifest.txt").read_text(encoding="utf-8"))
    return 0


if __name__ == "__main__":
    sys.exit(main())
