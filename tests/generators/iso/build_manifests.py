"""Manifiestos del corpus ISO9660 con lectores independientes (#94).

Uso: python3 -I build_manifests.py <dir_generado> <dir_manifiestos>

Para cada imagen de <dir_generado>/images escribe en <dir_manifiestos>:

- `<imagen>.info`: lo que dice `isoinfo -d` (identificador, tamaño, bloque, Joliet, Rock Ridge,
  El Torito) y el número de sesiones de `xorriso -toc`, como líneas `clave<TAB>valor`.
- `<imagen>.<espacio>.paths`: rutas de `isoinfo -f` (`iso9660`, y `rock_ridge` con `-R` o `joliet`
  con `-J` si existen), una por línea, sin la versión `;N` ni el punto final de los nombres ISO.
- `<imagen>.tsk.tsv`: entradas de The Sleuth Kit (`fls -r -p`) con tipo, tamaño, SHA-256 (`icat`)
  y ruta.

Ningún código de MemRescue interviene: la comparación la hace la prueba de Rust.
"""

import hashlib
import pathlib
import re
import subprocess
import sys


def run(*args: str) -> bytes:
    return subprocess.run(args, check=True, capture_output=True).stdout


def text(*args: str, charset: str = "utf-8") -> str:
    return run(*args).decode(charset, "surrogateescape")


def strip_version(path: str) -> str:
    out = []
    for c in path.split("/"):
        c = re.sub(r";[0-9]+$", "", c)
        if len(c) > 1 and c.endswith("."):
            c = c[:-1]
        out.append(c)
    return "/".join(out)


def info(img: pathlib.Path) -> dict:
    d = {}
    for line in text("isoinfo", "-d", "-i", str(img)).splitlines():
        if line.startswith("Volume id:"):
            d["volume_id"] = line.split(":", 1)[1].strip()
        elif line.startswith("Logical block size is:"):
            d["block_size"] = line.split(":", 1)[1].strip()
        elif line.startswith("Volume size is:"):
            d["volume_size"] = line.split(":", 1)[1].strip()
        elif line.startswith("Joliet with UCS level"):
            d["joliet_level"] = re.findall(r"\d+", line)[0]
        elif line.startswith("Rock Ridge signatures version"):
            d["rock_ridge"] = "1"
        elif "El Torito" in line or "Eltorito" in line:
            d["el_torito"] = "1"
    toc = subprocess.run(
        ["xorriso", "-no_rc", "-indev", str(img), "-toc"], capture_output=True
    ).stdout.decode("utf-8", "replace")
    d["sessions"] = str(sum(1 for line in toc.splitlines() if line.startswith("ISO session")))
    return d


def paths(img: pathlib.Path, flag: str | None) -> list:
    # Joliet: isoinfo escribe los nombres UCS-2 en ISO-8859-1 (los nombres del árbol de prueba
    # caben en ese juego); Rock Ridge y el espacio ISO salen como bytes, UTF-8 en el ejecutor.
    charset = "latin-1" if flag == "-J" else "utf-8"
    args = ["isoinfo", "-f", "-i", str(img)] + ([flag] if flag else [])
    out = set()
    for line in text(*args, charset=charset).splitlines():
        line = line.strip()
        if not line or line in ("/.", "/.."):
            continue
        out.add(strip_version(line) if flag is None else line)
    return sorted(out)


def tsk(img: pathlib.Path) -> list:
    rows = []
    out = text("fls", "-r", "-p", "-m", "/", str(img))
    for line in out.splitlines():
        f = line.split("|")
        name, inode, mode, size = f[1], f[2], f[3], int(f[6])
        parts = name.split("/")
        if parts[-1] in (".", "..") or "$OrphanFiles" in name:
            continue
        kind = "d" if mode.startswith("d/") else ("l" if mode.startswith("l/") else "r")
        sha = "-"
        if kind == "r":
            sha = hashlib.sha256(run("icat", str(img), inode.split("-")[0])).hexdigest()
        rows.append("\t".join([kind, str(size), sha, name]))
    return rows


def main() -> int:
    gen, dest = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2])
    dest.mkdir(parents=True, exist_ok=True)
    for img in sorted((gen / "images").glob("*.iso")):
        d = info(img)
        (dest / f"{img.stem}.info").write_text(
            "".join(f"{k}\t{v}\n" for k, v in sorted(d.items())), encoding="utf-8"
        )
        spaces = [("iso9660", None)]
        if d.get("rock_ridge"):
            spaces.append(("rock_ridge", "-R"))
        if d.get("joliet_level"):
            spaces.append(("joliet", "-J"))
        for ns, flag in spaces:
            p = paths(img, flag)
            (dest / f"{img.stem}.{ns}.paths").write_text(
                "\n".join(p) + "\n", encoding="utf-8", errors="surrogateescape"
            )
        rows = tsk(img)
        (dest / f"{img.stem}.tsk.tsv").write_text(
            "\n".join(rows) + "\n", encoding="utf-8", errors="surrogateescape"
        )
        print(f"{img.name}: {d}, {len(rows)} entradas de TSK")
    return 0


if __name__ == "__main__":
    sys.exit(main())
