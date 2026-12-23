"""Ayudante del generador del corpus Ext (#92).

- `python3 -I ext_content.py SEMILLA TAMAÑO DESTINO [HUECOS]`: escribe DESTINO con el contenido
  determinista de la semilla (SHAKE-256) e imprime su SHA-256. HUECOS es una lista opcional de
  tramos `inicio:longitud` (bytes) que se dejan como huecos del fichero disperso (leen ceros).
- `python3 -I ext_content.py --mark INTENT RUTA ESTADO`: cambia el estado previsto de RUTA en el
  fichero de intent (TSV: ruta, SHA-256, estado).
"""

import hashlib
import sys


def content(seed: int, size: int) -> bytes:
    if size == 0:
        return b""
    return hashlib.shake_256(f"memrescue-ext-{seed}".encode()).digest(size)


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
    data = bytearray(content(seed, size))
    holes = []
    if len(sys.argv) > 4 and sys.argv[4]:
        for h in sys.argv[4].split(","):
            start, length = (int(x) for x in h.split(":"))
            holes.append((start, min(start + length, size)))
            data[start : min(start + length, size)] = bytes(min(length, size - start))
    # Los huecos se crean saltando con seek: el fichero queda disperso en el sistema anfitrión y
    # mke2fs -d no les asigna bloques.
    with open(dest, "wb") as f:
        pos = 0
        for start, end in sorted(holes):
            f.write(data[pos:start])
            f.seek(end)
            pos = end
        f.write(data[pos:])
        f.truncate(size)
    print(hashlib.sha256(bytes(data)).hexdigest())
    return 0


if __name__ == "__main__":
    sys.exit(main())
