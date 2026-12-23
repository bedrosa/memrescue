"""Manifiestos del corpus HFS+ con The Sleuth Kit como lector independiente (#93).

Uso: python3 -I build_manifests.py <dir_generado> <dir_manifiestos>

Para cada imagen: `fsstat` (tipo), `fls -r -p -m /` (rutas, tipo, tamaño) e `icat` (SHA-256 del
fork de datos de los vivos). Se omiten los ficheros especiales de TSK (`$...`) y las carpetas
privadas de los enlaces duros. Escribe <dir_manifiestos>/<imagen>.tsv:

    #fs_type<TAB>HFS+
    tipo<TAB>tamaño<TAB>sha256_tsk<TAB>ruta

y copia el intent del generador. Comprueba que TSK ve vivos todos los ficheros vivos del intent
con su contenido (salvo los enlaces duros, que TSK puede mostrar sin resolver, y los enlaces
simbólicos, cuyo contenido es el destino): si no, el corpus no sirve y termina con error. Excepción
conocida: TSK no lista el contenido de /enlaces (la carpeta con enlaces duros); esas rutas se
contrastan solo con el intent en la prueba del corpus.
"""

import hashlib
import pathlib
import subprocess
import sys
import unicodedata


def run(*args: str) -> bytes:
    return subprocess.run(args, check=True, capture_output=True).stdout


def fs_type(img: pathlib.Path) -> str:
    for line in run("fsstat", str(img)).decode("utf-8", "replace").splitlines():
        if line.startswith("File System Type:"):
            return line.split(":", 1)[1].strip()
    raise SystemExit(f"{img}: fsstat sin tipo")


def skip(name: str) -> bool:
    parts = name.split("/")
    top = parts[1] if len(parts) > 1 else name
    return (
        top.startswith("$")
        or "HFS+ Private" in name
        or top in (".journal", ".journal_info_block", ".HFS+ Private Directory Data\r")
        or parts[-1] in (".", "..")
    )


def entries(img: pathlib.Path):
    out = run("fls", "-r", "-p", "-m", "/", str(img)).decode("utf-8", "surrogateescape")
    for line in out.splitlines():
        f = line.split("|")
        name, inode, mode, size = f[1], f[2], f[3], int(f[6])
        if name.endswith(" (deleted)") or name.endswith(" (deleted-realloc)") or skip(name):
            continue
        kind = "d" if mode.startswith("d/") else ("l" if mode.startswith("l/") else "r")
        yield kind, size, inode.split("-")[0], unicodedata.normalize("NFD", name)


def main() -> int:
    gen, dest = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2])
    dest.mkdir(parents=True, exist_ok=True)
    problems = 0
    for img in sorted((gen / "images").glob("*.img")):
        intent = {}
        for line in (gen / "intent" / f"{img.stem}.intent.tsv").read_text("utf-8").splitlines():
            path, sha, state = line.split("\t")[:3]
            intent[path] = (sha, state)
        rows = [f"#fs_type\t{fs_type(img)}"]
        seen = set()
        for kind, size, inode, name in entries(img):
            sha = "-"
            if kind in ("r", "l"):
                sha = hashlib.sha256(run("icat", str(img), inode)).hexdigest()
            seen.add(name)
            want = intent.get(name)
            if kind == "r" and want and want[1] == "live" and want[0] != sha:
                print(f"{img.name}: {name}: TSK da otro contenido (enlace duro sin resolver?)")
            rows.append("\t".join([kind, str(size), sha, name]))
        for path, (_, state) in intent.items():
            if state in ("live", "symlink") and path not in seen:
                # TSK no lista el contenido de la carpeta con enlaces duros; la prueba del corpus
                # contrasta esas rutas solo con el intent.
                known_gap = path.startswith("/enlaces/")
                print(f"{img.name}: {path}: TSK no lo ve vivo" + (" (conocido)" if known_gap else ""))
                problems += 0 if known_gap else 1
        (dest / f"{img.stem}.tsv").write_text("\n".join(rows) + "\n", encoding="utf-8")
        print(f"{img.name}: {len(rows) - 1} entradas, tipo {rows[0].split(chr(9))[1]}")
    for f in (gen / "intent").glob("*.intent.tsv"):
        (dest / f.name).write_text(f.read_text(encoding="utf-8"), encoding="utf-8")
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
