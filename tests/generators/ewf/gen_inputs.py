#!/usr/bin/env python3
"""Genera los volcados RAW deterministas que ewfacquire convierte en el corpus EWF (issue #97).

Uso: python3 -I gen_inputs.py <directorio_salida>

Cada entrada mezcla zonas pseudoaleatorias (SHAKE-256 con semilla, incompresibles), zonas a cero
(trozos que deflate reduce al mínimo), texto repetido (muy compresible) y bytes sueltos, para que
los trozos queden comprimidos, sin comprimir o casi vacíos según el nivel de compresión. Los
tamaños no siempre son múltiplos del tamaño de trozo, de modo que el último trozo es parcial.

Escribe <dir>/<nombre>.raw y <dir>/inputs.txt con «nombre tamaño sha256» por línea.
"""
from __future__ import annotations

import hashlib
import sys
from pathlib import Path

KIB = 1024
MIB = 1024 * KIB

# nombre -> tamaño en bytes (múltiplo de 4096 para poder adquirirlo con sectores de 4096 B).
INPUTS = {
    "mixed-3m": 3 * MIB + 7 * 4096,
    "mixed-12m": 12 * MIB + 3 * 4096,
    "random-6m": 6 * MIB,
    "sparse-2m": 2 * MIB,
}


def stream(seed: str, n: int) -> bytes:
    return hashlib.shake_256(seed.encode()).digest(n)


def build(name: str, size: int) -> bytes:
    out = bytearray(size)
    if name.startswith("random"):
        out[:] = stream(name, size)
        return bytes(out)
    if name.startswith("sparse"):
        # Casi todo ceros: solo unas pocas marcas, una por MiB.
        for i in range(0, size, MIB):
            mark = f"marca {name} {i}".encode()
            out[i + 100:i + 100 + len(mark)] = mark
        return bytes(out)
    # Mezcla por zonas de 48 KiB (no alineadas con los trozos de 32 KiB).
    zone = 48 * KIB
    text = (f"MemRescue corpus EWF {name} - texto repetido muy compresible. " * 64).encode()
    for k, start in enumerate(range(0, size, zone)):
        end = min(size, start + zone)
        kind = k % 4
        if kind == 0:
            out[start:end] = stream(f"{name}/{k}", end - start)
        elif kind == 1:
            pass  # ceros
        elif kind == 2:
            for p in range(start, end, len(text)):
                q = min(end, p + len(text))
                out[p:q] = text[: q - p]
        else:
            r = stream(f"{name}/{k}", (end - start) // 64)
            for j, b in enumerate(r):
                out[start + j * 64] = b
    out[-1] = 0xA5
    return bytes(out)


def main() -> int:
    if len(sys.argv) != 2:
        print(__doc__, file=sys.stderr)
        return 2
    d = Path(sys.argv[1])
    d.mkdir(parents=True, exist_ok=True)
    lines = []
    for name, size in INPUTS.items():
        data = build(name, size)
        assert len(data) == size
        (d / f"{name}.raw").write_bytes(data)
        lines.append(f"{name} {size} {hashlib.sha256(data).hexdigest()}")
    (d / "inputs.txt").write_text("\n".join(lines) + "\n", encoding="utf-8")
    print("\n".join(lines))
    return 0


if __name__ == "__main__":
    sys.exit(main())
