"""Comprueba una extracción de `memrescue-cli hfsplus-extract --deleted` contra el intent (#93).

Uso: python3 -I check_extract.py <intent.tsv> <carpeta_extraída>

Cada fichero vivo del intent debe estar con su SHA-256 (y su fork de recursos en `nombre.rsrc`
si lo tiene, y con el nombre acortado `prefijo~HASH.ext` si el original es demasiado largo para el
destino); los enlaces simbólicos no se crean. Un borrado «deleted_clean» que aparezca debe
tener su contenido original si tiene su tamaño original (un registro viejo de una versión anterior
del fichero da otro tamaño); los que no aparezcan se cuentan (HFS+ no conserva siempre el registro
de un borrado).
"""

import hashlib
import pathlib
import sys
import unicodedata


def shortened(got: dict, path: str) -> str:
    """Nombre acortado por la política de nombres de destino (`prefijo~HASH.ext`), si lo hay."""
    folder, name = path.rsplit("/", 1)
    for p in got:
        f, n = p.rsplit("/", 1)
        if f == folder and "~" in n and len(n) < len(name) and name.startswith(n.split("~")[0]):
            return p
    return path


def main() -> int:
    intent, out = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2])
    got = {}
    for f in out.rglob("*"):
        if f.is_file():
            rel = unicodedata.normalize("NFD", "/" + f.relative_to(out).as_posix())
            b = f.read_bytes()
            got[rel] = (hashlib.sha256(b).hexdigest(), len(b))
    problems = found = missing = 0
    for line in intent.read_text(encoding="utf-8").splitlines():
        path, sha, state, rsrc, size = line.split("\t")
        if state == "live":
            if path not in got:
                path = shortened(got, path)
            if got.get(path, ("", 0))[0] != sha:
                print(f"{path}: falta o contenido distinto")
                problems += 1
            if rsrc != "-" and got.get(path + ".rsrc", ("", 0))[0] != rsrc:
                print(f"{path}: fork de recursos ausente o distinto")
                problems += 1
        elif state == "symlink" and path in got:
            print(f"{path}: el enlace simbólico no debía escribirse")
            problems += 1
        elif state == "deleted_clean":
            name = path.rsplit("/", 1)[1]
            stem, dot, ext = name.rpartition(".")
            cands = [
                h
                for p, h in got.items()
                if p.rsplit("/", 1)[1] in (name, f"{stem} (borrado){dot}{ext}" if dot else f"{name} (borrado)")
            ]
            if not cands:
                missing += 1
            elif any(n == int(size) and h != sha for h, n in cands):
                print(f"{path}: borrado recuperado con su tamaño y otro contenido")
                problems += 1
            elif any(h == sha for h, _ in cands):
                found += 1
            else:
                missing += 1
    print(f"{len(got)} ficheros extraídos; borrados limpios: {found} recuperados, {missing} sin registro; {problems} problemas")
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
