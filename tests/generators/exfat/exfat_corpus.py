#!/usr/bin/env python3
"""Corpus exFAT (issue #86, ADR-035) en un ejecutor Linux desechable (workflow exfat-corpus.yml).

Uso: sudo python3 -I tests/generators/exfat/exfat_corpus.py <directorio_salida>

Necesita: mkfs.exfat y fsck.exfat (paquete exfatprogs), el controlador exfat del núcleo de Linux
(montaje con loop, por eso sudo), The Sleuth Kit (fls, icat) y python3. Nunca se ejecuta en el
equipo del desarrollador: solo trabaja con ficheros de imagen nuevos dentro de <directorio_salida>.

Para cada escenario:
  1. mkfs.exfat crea el volumen (tamaño de clúster y etiqueta del escenario).
  2. Se monta con el controlador del núcleo y se puebla con contenido determinista (SHAKE-256 con
     semilla): directorios, nombres Unicode y largos, vacíos, contiguos, fragmentados (escrituras
     intercaladas), ValidDataLength < DataLength (truncate que extiende) y borrados (ficheros
     contiguos y fragmentados, un directorio con su contenido y, en un escenario, un borrado cuyos
     clústeres se reutilizan llenando el volumen). La intención (rutas, SHA-256 originales de lo
     que se borra) se guarda aparte.
  3. Se desmonta y fsck.exfat -n debe aceptar el volumen.
  4. Oráculos independientes de MemRescue y entre sí:
     - el controlador del núcleo, montado en solo lectura: rutas vivas, tamaños y SHA-256;
     - The Sleuth Kit: fls -r -p (vivos y borrados, «*») debe ver las mismas rutas vivas y cada
       borrado de la intención.
  5. Manifiesto <nombre>.tsv (texto, una línea por elemento):
       volume  <etiqueta>  <bytes de clúster>
       dir     <ruta>
       file    <ruta>  <tamaño>  <sha256 del núcleo>
       deleted <ruta>  <tamaño>  <sha256 original>  <contiguous|fragmented>  <intact|overwritten>
La prueba `cargo test -p mr-fs-exfat --test exfat_corpus -- --ignored` (variable MR_EXFAT_CORPUS)
compara el lector con los manifiestos.
"""
from __future__ import annotations

import hashlib
import os
import shutil
import subprocess
import sys
from pathlib import Path

MIB = 1024 * 1024


def data(seed: str, n: int) -> bytes:
    return hashlib.shake_256(seed.encode()).digest(n) if n else b""


def sha(b: bytes) -> str:
    return hashlib.sha256(b).hexdigest()


def run(*args: str, check: bool = True) -> subprocess.CompletedProcess:
    r = subprocess.run(list(args), capture_output=True)
    if check and r.returncode != 0:
        raise SystemExit(
            f"falló {' '.join(args)} ({r.returncode}):\n{r.stdout.decode(errors='replace')}"
            f"\n{r.stderr.decode(errors='replace')}"
        )
    return r


class Volume:
    def __init__(self, image: Path, mnt: Path) -> None:
        self.image = image
        self.mnt = mnt
        self.intent_deleted: dict[str, tuple[int, str, str, str]] = {}

    def mount(self, ro: bool = False) -> None:
        opts = "loop,ro" if ro else "loop"
        run("mount", "-t", "exfat", "-o", opts, str(self.image), str(self.mnt))

    def umount(self) -> None:
        run("sync")
        run("umount", str(self.mnt))

    def p(self, rel: str) -> Path:
        return self.mnt / rel.lstrip("/")

    def write(self, rel: str, content: bytes) -> None:
        with open(self.p(rel), "wb") as f:
            f.write(content)
            f.flush()
            os.fsync(f.fileno())

    def interleave(self, a: str, b: str, seed: str, chunk: int, rounds: int) -> None:
        """Escrituras alternas en dos ficheros: ninguno de los dos queda contiguo."""
        with open(self.p(a), "wb") as fa, open(self.p(b), "wb") as fb:
            for i in range(rounds):
                for f, name in ((fa, a), (fb, b)):
                    f.write(data(f"{seed}:{name}", (i + 1) * chunk)[i * chunk :])
                    f.flush()
                    os.fsync(f.fileno())

    def delete(self, rel: str, layout: str, state: str = "intact") -> None:
        content = self.p(rel).read_bytes()
        self.intent_deleted[rel] = (len(content), sha(content), layout, state)
        self.p(rel).unlink()
        run("sync")


def populate(v: Volume, scenario: str, cluster: int) -> None:
    mk = lambda rel: v.p(rel).mkdir()  # noqa: E731
    if scenario in ("basic", "big_clusters"):
        mk("/docs")
        mk("/docs/año 2024")
        mk("/vacía")
        v.write("/léeme.txt", b"Hola desde exFAT.\n")
        v.write("/docs/año 2024/informe con un nombre bastante largo de más de quince.txt",
                data("largo", 3 * cluster + 17))
        v.write("/docs/vacío.bin", b"")
        v.write("/docs/grande.bin", data("grande", 1 * MIB + 123))
        v.interleave("/docs/frag-a.bin", "/docs/frag-b.bin", "frag", cluster, 6)
        # ValidDataLength < DataLength: escribir poco y extender con truncate.
        v.write("/docs/vdl.bin", data("vdl", 1000))
        os.truncate(v.p("/docs/vdl.bin"), 5 * cluster + 7)
        v.write("/日本語のファイル.txt", data("cjk", 777))
        # Borrados.
        v.write("/borrar-contiguo.bin", data("bc", 2 * cluster + 99))
        v.interleave("/borrar-frag.bin", "/queda-frag.bin", "bf", cluster, 4)
        mk("/carpeta-borrada")
        v.write("/carpeta-borrada/dentro.txt", data("dentro", 300))
        v.write("/carpeta-borrada/otro.bin", data("otro", cluster + 1))
        run("sync")
        v.delete("/borrar-contiguo.bin", "contiguous")
        v.delete("/borrar-frag.bin", "fragmented")
        v.delete("/carpeta-borrada/dentro.txt", "contiguous")
        v.delete("/carpeta-borrada/otro.bin", "contiguous")
        v.p("/carpeta-borrada").rmdir()
    elif scenario == "small_clusters":
        mk("/muchos")
        for i in range(120):
            v.write(f"/muchos/fichero número {i:03d}.dat", data(f"m{i}", (i * 37) % 2000))
        # Las escrituras van antes de los borrados: después, el asignador reutilizaría los
        # clústeres liberados y los borrados ya no estarían intactos.
        v.interleave("/x.bin", "/y.bin", "xy", cluster, 10)
        for i in range(0, 120, 7):
            v.delete(f"/muchos/fichero número {i:03d}.dat", "contiguous")
    elif scenario == "overwritten":
        v.write("/conservado.txt", b"se queda\n")
        # En un subdirectorio: el relleno se crea en la raíz y no reutiliza las entradas borradas.
        mk("/sub")
        v.write("/sub/sobrescrito.bin", data("sobre", 64 * 1024))
        v.delete("/sub/sobrescrito.bin", "contiguous", "overwritten")
        # Llenar el volumen (sin búfer): los clústeres liberados se reutilizan.
        with open(v.p("/relleno.bin"), "wb", buffering=0) as f:
            i = 0
            try:
                while True:
                    f.write(data(f"relleno{i}", 64 * 1024))
                    i += 1
            except OSError:
                pass
        run("sync")
    else:
        raise SystemExit(f"escenario desconocido: {scenario}")


SCENARIOS = [
    # nombre, escenario, MiB, clúster, etiqueta
    ("exfat_basic", "basic", 64, 4096, "MRCORPUS"),
    ("exfat_32k", "big_clusters", 96, 32768, "GRANDES"),
    ("exfat_512", "small_clusters", 16, 512, "PEQUENOS"),
    ("exfat_overwritten", "overwritten", 8, 4096, "LLENO"),
]


def live_from_kernel(v: Volume) -> tuple[list[str], list[tuple[str, int, str]]]:
    dirs, files = [], []
    for root, dnames, fnames in os.walk(v.mnt):
        dnames.sort()
        rel_root = "/" + os.path.relpath(root, v.mnt).replace(os.sep, "/")
        rel_root = "/" if rel_root == "/." else rel_root
        for d in dnames:
            dirs.append((rel_root.rstrip("/") + "/" + d))
        for f in sorted(fnames):
            b = Path(root, f).read_bytes()
            files.append((rel_root.rstrip("/") + "/" + f, len(b), sha(b)))
    return sorted(dirs), sorted(files)


def tsk_listing(image: Path) -> tuple[set[str], set[str]]:
    """Rutas vivas y borradas según fls (sin las entradas de metadatos «$...»)."""
    out = run("fls", "-r", "-p", "-f", "exfat", str(image)).stdout.decode("utf-8", "replace")
    live, deleted = set(), set()
    for line in out.splitlines():
        if "\t" not in line:
            continue
        head, path = line.split("\t", 1)
        name = path.rsplit("/", 1)[-1]
        # Metadatos que TSK presenta como ficheros: «$ALLOC_BITMAP», «$UPCASE_TABLE»... y la
        # etiqueta («NOMBRE (Volume Label Entry)»).
        if name.startswith("$") or path.startswith("$") or path.endswith("(Volume Label Entry)"):
            continue
        (deleted if "*" in head else live).add("/" + path)
    return live, deleted


def main() -> int:
    if len(sys.argv) != 2:
        print(__doc__)
        return 2
    out = Path(sys.argv[1]).resolve()
    (out / "images").mkdir(parents=True, exist_ok=True)
    (out / "manifests").mkdir(parents=True, exist_ok=True)
    mnt = out / "mnt"
    mnt.mkdir(exist_ok=True)
    sums = []
    for name, scenario, mib, cluster, label in SCENARIOS:
        image = out / "images" / f"{name}.img"
        image.unlink(missing_ok=True)
        with open(image, "wb") as f:
            f.truncate(mib * MIB)
        run("mkfs.exfat", "-c", str(cluster), "-L", label, str(image))
        v = Volume(image, mnt)
        v.mount()
        try:
            populate(v, scenario, cluster)
        finally:
            v.umount()
        fsck = run("fsck.exfat", "-n", str(image), check=False)
        if fsck.returncode != 0:
            raise SystemExit(f"fsck.exfat rechaza {name}:\n{fsck.stdout.decode()}{fsck.stderr.decode()}")
        v.mount(ro=True)
        try:
            dirs, files = live_from_kernel(v)
        finally:
            v.umount()
        tsk_live, tsk_deleted = tsk_listing(image)
        kernel_live = set(dirs) | {f[0] for f in files}
        if tsk_live != kernel_live:
            raise SystemExit(
                f"{name}: TSK y el núcleo no ven las mismas rutas vivas:\n"
                f"  solo TSK: {sorted(tsk_live - kernel_live)}\n"
                f"  solo núcleo: {sorted(kernel_live - tsk_live)}"
            )
        missing = set(v.intent_deleted) - tsk_deleted
        if missing:
            raise SystemExit(f"{name}: TSK no ve los borrados {sorted(missing)}")
        lines = [f"volume\t{label}\t{cluster}"]
        lines += [f"dir\t{d}" for d in dirs]
        lines += [f"file\t{p}\t{n}\t{h}" for p, n, h in files]
        lines += [
            f"deleted\t{p}\t{n}\t{h}\t{layout}\t{state}"
            for p, (n, h, layout, state) in sorted(v.intent_deleted.items())
        ]
        (out / "manifests" / f"{name}.tsv").write_text("\n".join(lines) + "\n", encoding="utf-8")
        sums.append(f"{sha(image.read_bytes())}  {name}.img")
        print(f"{name}: {len(dirs)} directorios, {len(files)} ficheros, "
              f"{len(v.intent_deleted)} borrados; TSK ve {len(tsk_deleted)} entradas borradas")
    (out / "images" / "SHA256SUMS").write_text("\n".join(sums) + "\n")
    shutil.rmtree(mnt, ignore_errors=True)
    owner = os.environ.get("SUDO_UID"), os.environ.get("SUDO_GID")
    if all(owner):
        for p in [out, *out.rglob("*")]:
            os.chown(p, int(owner[0]), int(owner[1]))
    return 0


if __name__ == "__main__":
    sys.exit(main())
