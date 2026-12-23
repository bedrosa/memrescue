"""Compara una extracción (memrescue-cli btrfs-extract o btrfs restore) con el manifiesto (#95).

Uso: python3 -I check_extract.py <manifiesto.tsv> <carpeta> [--subset]

Cada fichero regular del manifiesto debe estar en la carpeta con su SHA-256 (con --subset, solo
se comprueban los que están: para `btrfs restore`, que no restaura todo igual). No debe haber
ficheros que no estén en el manifiesto ni con otro contenido.
"""

import hashlib
import pathlib
import sys


def main() -> int:
    manifest, folder = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2])
    subset = "--subset" in sys.argv[3:]
    want = {}
    for line in manifest.read_text(encoding="utf-8").splitlines():
        k, _, extra, path = line.split("\t", 3)
        if k == "r":
            want[path] = extra
    got = {}
    for f in folder.rglob("*"):
        if f.is_file() and not f.is_symlink():
            rel = "/" + f.relative_to(folder).as_posix()
            got[rel] = hashlib.sha256(f.read_bytes()).hexdigest()
    problems = 0
    for path, sha in want.items():
        g = got.get(path)
        if g is None and subset:
            continue
        if g != sha:
            print(f"{path}: falta o contenido distinto")
            problems += 1
    for p in sorted(set(got) - set(want)):
        print(f"{p}: no está en el manifiesto")
        problems += 1
    checked = len(set(got) & set(want))
    print(f"{checked} ficheros comprobados, {problems} problemas")
    if checked == 0:
        return 1
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
