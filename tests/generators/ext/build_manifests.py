"""Manifiestos del corpus Ext con The Sleuth Kit y debugfs como lectores independientes (#92).

Uso: python3 -I build_manifests.py <dir_generado> <dir_manifiestos>

Para cada imagen de <dir_generado>/images: `fsstat` (tipo, informativo), `fls -r -p -m /` (rutas,
tipo, tamaño, borrados) e `icat` (vivos) para el SHA-256 del contenido, y `debugfs -R lsdel`
(inodos borrados). Une el intent del generador (SHA-256 original y estado previsto) y escribe
<dir_manifiestos>/<imagen>.tsv:

    #fs_type<TAB>Ext4
    #lsdel<TAB>12,13,57
    tipo<TAB>borrado<TAB>tamaño<TAB>sha256_tsk<TAB>sha256_original<TAB>previsto<TAB>ruta

`tipo` es r (fichero), d (directorio), l (enlace simbólico) u o (otro). Comprueba además que TSK
ve exactamente los ficheros vivos del intent con su contenido original (si no, el corpus no sirve y
el script termina con error).
"""

import hashlib
import pathlib
import re
import subprocess
import sys

SPECIAL = ("$OrphanFiles",)


def run(*args: str) -> bytes:
    return subprocess.run(args, check=True, capture_output=True).stdout


def fs_type(img: pathlib.Path) -> str:
    for line in run("fsstat", str(img)).decode("utf-8", "replace").splitlines():
        if line.startswith("File System Type:"):
            return line.split(":", 1)[1].strip()
    raise SystemExit(f"{img}: fsstat sin tipo")


def lsdel(img: pathlib.Path) -> list:
    out = subprocess.run(
        ["debugfs", "-R", "lsdel", str(img)], check=True, capture_output=True
    ).stdout.decode("utf-8", "replace")
    inodes = []
    for line in out.splitlines():
        m = re.match(r"\s*(\d+)\s+\d+\s+\d+", line)
        if m:
            inodes.append(int(m.group(1)))
    return inodes


def entries(img: pathlib.Path):
    out = run("fls", "-r", "-p", "-m", "/", str(img)).decode("utf-8", "surrogateescape")
    for line in out.splitlines():
        f = line.split("|")
        name, inode, mode, size = f[1], f[2], f[3], int(f[6])
        deleted = False
        for suffix in (" (deleted)", " (deleted-realloc)"):
            if name.endswith(suffix):
                name, deleted = name[: -len(suffix)], True
        parts = name.split("/")
        top = parts[1] if len(parts) > 1 else name
        if top in SPECIAL or parts[-1] in (".", ".."):
            continue
        t = mode[0] if mode[0] != "-" else mode[2:3]
        kind = {"r": "r", "d": "d", "l": "l"}.get(t, "o")
        if kind == "l" and " -> " in name:
            # fls -m añade el destino del enlace al nombre.
            name = name.split(" -> ", 1)[0]
        yield kind, deleted, size, inode.split("-")[0], name


def main() -> int:
    gen, dest = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2])
    dest.mkdir(parents=True, exist_ok=True)
    problems = 0
    for img in sorted((gen / "images").glob("*.img")):
        intent = {}
        text = (gen / "intent" / f"{img.stem}.intent.tsv").read_text(encoding="utf-8")
        for line in text.splitlines():
            path, sha, state = line.split("\t")
            intent[path] = (sha, state)
        deleted_inodes = lsdel(img)
        rows = [
            f"#fs_type\t{fs_type(img)}",
            "#lsdel\t" + ",".join(str(i) for i in deleted_inodes),
        ]
        live_seen = set()
        for kind, deleted, size, inode, name in entries(img):
            sha = "-"
            if kind == "r" and not deleted:
                sha = hashlib.sha256(run("icat", str(img), inode)).hexdigest()
            orig, state = intent.get(name, ("-", "-"))
            if not deleted and kind == "r" and state == "live":
                live_seen.add(name)
                if orig != sha:
                    print(f"{img.name}: {name}: TSK no da el contenido original")
                    problems += 1
            rows.append(
                "\t".join([kind, "1" if deleted else "0", str(size), sha, orig, state, name])
            )
        for path, (_, state) in intent.items():
            if state == "live" and path not in live_seen:
                print(f"{img.name}: {path}: TSK no lo ve vivo")
                problems += 1
        (dest / f"{img.stem}.tsv").write_text("\n".join(rows) + "\n", encoding="utf-8")
        print(f"{img.name}: {len(rows) - 2} entradas, {len(deleted_inodes)} inodos en lsdel")
    # Copia del intent junto a los manifiestos (lo usa la prueba de Rust).
    for f in (gen / "intent").glob("*.intent.tsv"):
        (dest / f.name).write_text(f.read_text(encoding="utf-8"), encoding="utf-8")
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
