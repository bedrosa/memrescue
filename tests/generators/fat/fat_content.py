"""Ayudante del generador del corpus FAT (#85).

- `python3 -I fat_content.py SEMILLA TAMAÑO DESTINO`: escribe DESTINO con el contenido
  determinista de la semilla (SHAKE-256) e imprime su SHA-256.
- `python3 -I fat_content.py --mark INTENT RUTA ESTADO`: cambia el estado previsto de RUTA en el
  fichero de intent (TSV: ruta, SHA-256, estado).
"""

import hashlib
import sys


def content(seed: int, size: int) -> bytes:
    if size == 0:
        return b""
    return hashlib.shake_256(f"memrescue-fat-{seed}".encode()).digest(size)


def mark(path: str, target: str, state: str) -> int:
    with open(path, encoding="utf-8") as f:
        rows = [line.rstrip("\n").split("\t") for line in f]
    found = False
    for r in rows:
        if r[0] == target:
            r[2] = state
            found = True
    if not found:
        print(f"{target} no está en {path}", file=sys.stderr)
        return 1
    with open(path, "w", encoding="utf-8") as f:
        f.write("".join("\t".join(r) + "\n" for r in rows))
    return 0


def main() -> int:
    if sys.argv[1] == "--mark":
        return mark(sys.argv[2], sys.argv[3], sys.argv[4])
    seed, size, dest = int(sys.argv[1]), int(sys.argv[2]), sys.argv[3]
    data = content(seed, size)
    with open(dest, "wb") as f:
        f.write(data)
    print(hashlib.sha256(data).hexdigest())
    return 0


if __name__ == "__main__":
    sys.exit(main())
