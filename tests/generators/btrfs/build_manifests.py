"""Manifiestos del corpus Btrfs con el controlador de Linux como lector independiente (#95).

Uso: python3 -I build_manifests.py <punto_de_montaje_ro_subvolid5> <prefijo_salida>

Recorre el volumen montado en solo lectura desde el subvolumen de nivel superior (5) y escribe:

- <prefijo>.tsv: tipo (d, r, l, p, ...), tamaño, SHA-256 (ficheros) o destino (enlaces), ruta.
- <prefijo>.subvols.tsv: id, padre, solo lectura (0/1), instantánea (0/1), ruta; y una línea
  `#default<TAB>id` con el subvolumen por defecto (`btrfs subvolume list` y `get-default`).
"""

import hashlib
import os
import stat
import subprocess
import sys


def kind(mode: int) -> str:
    for test, k in (
        (stat.S_ISDIR, "d"),
        (stat.S_ISREG, "r"),
        (stat.S_ISLNK, "l"),
        (stat.S_ISFIFO, "p"),
        (stat.S_ISSOCK, "s"),
        (stat.S_ISCHR, "c"),
        (stat.S_ISBLK, "b"),
    ):
        if test(mode):
            return k
    return "?"


def sha(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for b in iter(lambda: f.read(1 << 20), b""):
            h.update(b)
    return h.hexdigest()


def out(*args: str) -> str:
    return subprocess.run(args, check=True, capture_output=True, text=True).stdout


def main() -> int:
    m, prefix = sys.argv[1], sys.argv[2]
    rows = []
    for root, dirs, files in os.walk(m):
        dirs.sort()
        for name in sorted(dirs + files):
            p = os.path.join(root, name)
            st = os.lstat(p)
            k = kind(st.st_mode)
            rel = "/" + os.path.relpath(p, m)
            extra = "-"
            size = st.st_size if k in "rl" else 0
            if k == "r":
                extra = sha(p)
            elif k == "l":
                extra = os.readlink(p)
            rows.append(f"{k}\t{size}\t{extra}\t{rel}")
    with open(prefix + ".tsv", "w", encoding="utf-8") as f:
        f.write("\n".join(rows) + "\n")
    ro = set()
    for line in out("btrfs", "subvolume", "list", "-r", m).splitlines():
        ro.add(line.split()[1])
    subs = ["#default\t" + out("btrfs", "subvolume", "get-default", m).split()[1]]
    for line in out("btrfs", "subvolume", "list", "-p", "-q", m).splitlines():
        w = line.split()
        sid, parent, puuid = w[1], w[5], w[w.index("parent_uuid") + 1]
        path = line.split(" path ", 1)[1]
        snap = "0" if puuid == "-" else "1"
        subs.append(f"{sid}\t{parent}\t{1 if sid in ro else 0}\t{snap}\t/{path}")
    with open(prefix + ".subvols.tsv", "w", encoding="utf-8") as f:
        f.write("\n".join(subs) + "\n")
    print(f"{prefix}: {len(rows)} entradas, {len(subs) - 1} subvolúmenes")
    return 0


if __name__ == "__main__":
    sys.exit(main())
