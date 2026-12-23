"""Árbol de origen determinista del corpus ISO9660 (#94).

Uso: python3 -I make_tree.py <directorio> <intent.tsv> [conjunto]

Crea los ficheros del conjunto (`base`, `boot`, `s1` o `s2`) en <directorio> y escribe en
<intent.tsv> una línea por fichero regular: ruta (desde la raíz de la imagen), SHA-256 y tamaño.
El contenido es pseudoaleatorio con semilla fija, así que dos ejecuciones dan los mismos bytes.
"""

import hashlib
import os
import pathlib
import sys

LONG = "nombre largo de un fichero con mas de sesenta y cuatro caracteres para probar Rock Ridge y Joliet.txt"


def content(seed: int, size: int) -> bytes:
    x = (seed * 2654435761 + 1) & 0xFFFFFFFF
    out = bytearray()
    for _ in range(size):
        x ^= (x << 13) & 0xFFFFFFFF
        x ^= x >> 17
        x ^= (x << 5) & 0xFFFFFFFF
        out.append(x & 0xFF)
    return bytes(out)


def files(kind: str):
    if kind == "s1":
        return [("viejo.txt", 900, 50), ("comun/compartido.txt", 300, 51)]
    if kind == "s2":
        return [("nuevo.txt", 700, 52), ("comun/otro.bin", 5000, 53)]
    v = [
        ("readme.txt", 120, 1),
        ("Informe anual 2024.pdf", 2048 * 5 + 17, 2),
        ("ñandú año.bin", 2048 * 2 + 3, 3),
        ("vacio.dat", 0, 4),
        ("docs/carta.txt", 2048 + 9, 5),
        ("docs/sub/deep/hondo.txt", 333, 6),
        ("docs/MAYUS.TXT", 777, 7),
        ("bloque.bin", 2048 * 3, 8),
        (LONG, 1000, 9),
        ("/".join(f"n{i}" for i in range(1, 11)) + "/fondo.txt", 4000, 10),
    ]
    v += [(f"muchos/fichero numero {i}.txt", 50 + i, 100 + i) for i in range(1, 41)]
    if kind == "boot":
        v.append(("boot.img", 2048 * 4, 99))
    return v


def main() -> int:
    root, intent = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2])
    kind = sys.argv[3] if len(sys.argv) > 3 else "base"
    lines = []
    for rel, size, seed in files(kind):
        p = root / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        data = content(seed, size)
        p.write_bytes(data)
        lines.append(f"/{rel}\t{hashlib.sha256(data).hexdigest()}\t{size}")
    if kind in ("base", "boot"):
        link = root / "enlace"
        if not link.is_symlink():
            os.symlink("docs/carta.txt", link)
    with intent.open("a", encoding="utf-8") as f:
        f.write("\n".join(lines) + "\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
