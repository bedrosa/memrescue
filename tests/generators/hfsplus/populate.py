"""Rellena un volumen HFS+ montado con contenido determinista y anota la verdad (#93).

Uso (como root, en un ejecutor desechable): python3 -I populate.py <montaje> <intent.tsv>

Escribe ficheros (vacíos, pequeños, grandes, con nombres Unicode y largos), un directorio con
cientos de entradas (varias hojas e índices en el catálogo), ficheros fragmentados por escrituras
alternas (tramos de desbordamiento), forks de recursos (`fichero/rsrc` del controlador de
Linux), enlaces duros y simbólicos, y borra algunos ficheros al final (sus bloques no se
reutilizan: «deleted_clean»).

intent.tsv: ruta (NFD, como la guarda HFS+) <TAB> SHA-256 de los datos <TAB> estado (live,
symlink, deleted, deleted_clean) <TAB> SHA-256 del fork de recursos o «-» <TAB> tamaño de los
datos.
"""

import hashlib
import os
import sys
import unicodedata

ROOT = sys.argv[1]
INTENT = sys.argv[2]
rows = {}


def data(seed: int, size: int) -> bytes:
    out = bytearray()
    x = (seed * 2654435761 + 12345) & 0xFFFFFFFF | 1
    while len(out) < size:
        x ^= (x << 13) & 0xFFFFFFFF
        x ^= x >> 17
        x ^= (x << 5) & 0xFFFFFFFF
        out += x.to_bytes(4, "little")
    return bytes(out[:size])


def sha(b: bytes) -> str:
    return hashlib.sha256(b).hexdigest()


def nfd(p: str) -> str:
    return unicodedata.normalize("NFD", p)


def put(path: str, seed: int, size: int, state: str = "live") -> bytes:
    b = data(seed, size)
    full = ROOT + path
    os.makedirs(os.path.dirname(full), exist_ok=True)
    with open(full, "wb") as f:
        f.write(b)
    rows[nfd(path)] = [sha(b), state, "-", len(b)]
    return b


def rsrc(path: str, seed: int, size: int) -> None:
    b = data(seed, size)
    try:
        with open(ROOT + path + "/rsrc", "wb") as f:
            f.write(b)
    except OSError as e:
        print(f"sin fork de recursos en {path}: {e}")
        return
    rows[nfd(path)][2] = sha(b)


def mark(path: str, state: str) -> None:
    rows[nfd(path)][1] = state


def main() -> int:
    put("/léame.txt", 1, 120)
    put("/vacío.dat", 2, 0)
    put("/Informe anual 2024.pdf", 3, 300_000)
    put("/ñandú año/canción.mp3", 4, 70_000)
    put("/docs/sub/hondo/muy hondo.txt", 5, 333)
    put("/" + "nombre largo " * 18 + ".txt", 6, 10)
    put("/日本語のファイル.txt", 7, 4096)
    put("/한글 이름.txt", 8, 5000)
    for i in range(300):
        put(f"/muchos/fichero con nombre algo largo número {i:03d}.txt", 100 + i, 64 + i)
    # Fragmentación: escrituras alternas a dos ficheros (tramos de desbordamiento).
    a, b = bytearray(), bytearray()
    with open(ROOT + "/frag_a.bin", "wb") as fa, open(ROOT + "/frag_b.bin", "wb") as fb:
        for i in range(48):
            for f, acc, seed in ((fa, a, 1000 + i), (fb, b, 2000 + i)):
                chunk = data(seed, 65536 + 512 * i)
                f.write(chunk)
                f.flush()
                os.fsync(f.fileno())
                acc += chunk
    rows["/frag_a.bin"] = [sha(bytes(a)), "live", "-", len(a)]
    rows["/frag_b.bin"] = [sha(bytes(b)), "live", "-", len(b)]
    # Forks de recursos.
    put("/con recursos.txt", 9, 1000)
    rsrc("/con recursos.txt", 10, 7000)
    put("/solo recursos", 11, 0)
    rsrc("/solo recursos", 12, 300)
    # Enlaces duros (nodo indirecto en la carpeta privada) y simbólicos.
    put("/enlaces/original.bin", 13, 20_000)
    os.link(ROOT + "/enlaces/original.bin", ROOT + "/enlaces/duro.bin")
    os.makedirs(ROOT + "/enlaces/otra")
    os.link(ROOT + "/enlaces/original.bin", ROOT + "/enlaces/otra/duro2.bin")
    for p in ("/enlaces/duro.bin", "/enlaces/otra/duro2.bin"):
        rows[p] = list(rows["/enlaces/original.bin"])
    os.symlink("original.bin", ROOT + "/enlaces/simbólico")
    rows[nfd("/enlaces/simbólico")] = [sha(b"original.bin"), "symlink", "-", 12]
    os.symlink("../docs/sub", ROOT + "/enlaces/a carpeta")
    rows["/enlaces/a carpeta"] = [sha(b"../docs/sub"), "symlink", "-", 11]
    # Borrado cuyos bloques reutiliza otro fichero.
    put("/pisado.bin", 14, 200_000)
    os.remove(ROOT + "/pisado.bin")
    mark("/pisado.bin", "deleted")
    put("/nuevo.bin", 15, 200_000)
    # Borrados al final (bloques libres).
    put("/borrar/uno.bin", 16, 50_000)
    put("/borrar/dos.txt", 17, 900)
    for i in range(40):
        put(f"/borrar/lote/f{i:02d}.dat", 300 + i, 3000)
    put("/ultimo borrado.bin", 18, 123_456)
    # Sin esto el controlador borraría registros que nunca llegaron al disco con su tamaño y sus
    # extensiones (se escriben al volcar el inodo).
    os.sync()
    for p in ["/borrar/uno.bin", "/borrar/dos.txt", "/ultimo borrado.bin"] + [
        f"/borrar/lote/f{i:02d}.dat" for i in range(40)
    ]:
        os.remove(ROOT + p)
        mark(p, "deleted_clean")
    os.rmdir(ROOT + "/borrar/lote")
    os.sync()
    with open(INTENT, "w", encoding="utf-8") as f:
        for p, (s, st, r, n) in sorted(rows.items()):
            f.write(f"{p}\t{s}\t{st}\t{r}\t{n}\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
