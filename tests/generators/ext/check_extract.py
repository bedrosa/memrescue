"""Comprueba una extracción de `memrescue-cli ext-extract` contra el intent del generador (#92).

Uso: python3 -I check_extract.py <intent.tsv> <carpeta_extraída>

Cada fichero vivo del intent debe estar en la carpeta con su SHA-256 original y cada borrado
limpio también (ext-extract --deleted). Los ficheros de más que no están en el intent (borrados
no limpios) se informan.
"""

import hashlib
import pathlib
import sys


def main() -> int:
    intent, out = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2])
    want = {}
    for line in intent.read_text(encoding="utf-8").splitlines():
        path, sha, state = line.split("\t")
        want[path] = (sha, state)
    got = {}
    for f in out.rglob("*"):
        if f.is_file():
            rel = "/" + f.relative_to(out).as_posix()
            got[rel] = hashlib.sha256(f.read_bytes()).hexdigest()
    problems = 0
    for path, (sha, state) in want.items():
        if state in ("live", "deleted_clean") and got.get(path) != sha:
            print(f"{path}: falta o contenido distinto ({state})")
            problems += 1
    for p in sorted(p for p in got if p not in want):
        print(f"extra (borrado no limpio): {p}")
    print(f"{len(got)} ficheros extraídos, {problems} problemas")
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
