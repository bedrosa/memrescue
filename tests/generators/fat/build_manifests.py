"""Manifiestos del corpus FAT con The Sleuth Kit como lector independiente (#85).

Uso: python3 -I build_manifests.py <dir_generado> <dir_manifiestos>

Para cada imagen de <dir_generado>/images: `fsstat` (tipo de FAT), `fls -r -p -m /` (rutas, tipo,
tamaño, borrados) e `icat` (vivos) o `icat -r` (borrados, recuperación de TSK) para el SHA-256 del
contenido. Une el intent del generador (SHA-256 original y estado previsto) y escribe
<dir_manifiestos>/<imagen>.tsv:

    #fs_type<TAB>FAT16
    tipo<TAB>borrado<TAB>tamaño<TAB>sha256_tsk<TAB>sha256_original<TAB>previsto<TAB>ruta

Comprueba además que TSK ve exactamente los ficheros vivos del intent con su contenido original
(si no, el corpus no sirve y el script termina con error).
"""

import hashlib
import pathlib
import subprocess
import sys

SPECIAL = ("$MBR", "$FAT1", "$FAT2", "$OrphanFiles")


def run(*args: str) -> bytes:
    return subprocess.run(args, check=True, capture_output=True).stdout


def fs_type(img: pathlib.Path) -> str:
    for line in run("fsstat", str(img)).decode("utf-8", "replace").splitlines():
        if line.startswith("File System Type:"):
            return line.split(":", 1)[1].strip()
    raise SystemExit(f"{img}: fsstat sin tipo")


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
        if top in SPECIAL or parts[-1] in (".", "..") or "(Volume Label Entry)" in name:
            continue
        kind = "d" if mode.startswith("d/") else "r"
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
        rows = [f"#fs_type\t{fs_type(img)}"]
        live_seen = set()
        for kind, deleted, size, inode, name in entries(img):
            sha = "-"
            if kind == "r":
                data = run("icat", *(["-r"] if deleted else []), str(img), inode)
                sha = hashlib.sha256(data).hexdigest()
            orig, state = intent.get(name, ("-", "-"))
            if not deleted and kind == "r":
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
        print(f"{img.name}: {len(rows) - 1} entradas")
    # Copia del intent junto a los manifiestos (lo usa la prueba de Rust).
    for f in (gen / "intent").glob("*.intent.tsv"):
        (dest / f.name).write_text(f.read_text(encoding="utf-8"), encoding="utf-8")
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
