"""Comprueba una extracción de `memrescue-cli fat-extract` contra el intent del generador (#85).

Uso: python3 -I check_extract.py <intent.tsv> <carpeta_extraída>

Cada fichero vivo del intent debe estar en la carpeta con su SHA-256 original y cada borrado
limpio también (fat-extract --deleted). No debe haber ficheros de más que no estén en el intent
(salvo borrados no limpios, que se informan).
"""

import hashlib
import pathlib
import sys


def same_but_first_char(ours: str, theirs: str) -> bool:
    a, b = ours.split("/"), theirs.split("/")
    return len(a) == len(b) and all(
        x == y or (x.startswith("_") and len(x) == len(y) and x[1:] == y[1:]) for x, y in zip(a, b)
    )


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
        if state in ("live", "deleted_clean"):
            found = got.get(path)
            if found is None and state == "deleted_clean":
                # Sin nombre largo, el primer carácter de un borrado (fichero o directorio que lo
                # contiene) es desconocido y se presenta como «_».
                found = next((h for p, h in got.items() if same_but_first_char(p, path)), None)
            if found != sha:
                print(f"{path}: falta o contenido distinto ({state})")
                problems += 1
    extra = sorted(p for p in got if p not in want)
    for p in extra:
        print(f"extra (borrado no limpio o nombre recuperado): {p}")
    print(f"{len(got)} ficheros extraídos, {problems} problemas")
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
