"""Comprueba una extracción de `memrescue-cli iso-extract` contra el árbol de origen (#94).

Uso: python3 -I check_extract.py <intent.tsv> <carpeta_extraída> [--names]

Cada fichero del intent (ruta, SHA-256 y tamaño del árbol de origen) debe estar en la carpeta con
su contenido. Con `--names` (Rock Ridge) debe estar además en la misma ruta; sin ella (Joliet
recortado a 64 caracteres o nombres ISO9660) basta con que su contenido aparezca.
"""

import hashlib
import pathlib
import sys
from collections import Counter


def main() -> int:
    intent, out = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2])
    names = "--names" in sys.argv[3:]
    got = {}
    for f in out.rglob("*"):
        if f.is_file():
            got["/" + f.relative_to(out).as_posix()] = hashlib.sha256(f.read_bytes()).hexdigest()
    pool = Counter(got.values())
    problems = 0
    for line in intent.read_text(encoding="utf-8").splitlines():
        if not line:
            continue
        path, sha, _ = line.split("\t")
        if names:
            ok = got.get(path) == sha
        else:
            ok = pool[sha] > 0
            if ok:
                pool[sha] -= 1
        if not ok:
            print(f"{path}: falta o contenido distinto")
            problems += 1
    print(f"{len(got)} ficheros extraídos, {problems} problemas")
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
