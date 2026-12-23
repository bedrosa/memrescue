"""Puebla un volumen Btrfs montado (corpus de #95). Se ejecuta con sudo en el ejecutor desechable.

Uso: python3 -I populate.py <punto_de_montaje> <intent.tsv>

Contenido determinista; las operaciones siguen un orden fijo. Escribe en <intent.tsv> los
ficheros borrados después de una transacción confirmada (ruta y SHA-256 original), que deben
aparecer en alguna raíz de respaldo con su contenido verificado.
"""

import hashlib
import os
import subprocess
import sys


def data(seed: int, size: int) -> bytes:
    out = bytearray()
    x = (seed * 0x9E3779B97F4A7C15 + 1) & 0xFFFFFFFFFFFFFFFF
    while len(out) < size:
        x ^= (x << 13) & 0xFFFFFFFFFFFFFFFF
        x ^= x >> 7
        x ^= (x << 17) & 0xFFFFFFFFFFFFFFFF
        out += x.to_bytes(8, "little")
    return bytes(out[:size])


def text(size: int) -> bytes:
    line = b"MemRescue: linea de texto comprimible para el corpus Btrfs 0123456789\n"
    return (line * (size // len(line) + 1))[:size]


def put(path: str, content: bytes) -> None:
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "wb") as f:
        f.write(content)


def run(*args: str) -> None:
    subprocess.run(args, check=True, stdout=subprocess.DEVNULL)


def sync(m: str) -> None:
    run("btrfs", "filesystem", "sync", m)


def main() -> int:
    m, intent = sys.argv[1], sys.argv[2]
    j = lambda *p: os.path.join(m, *p)  # noqa: E731
    os.makedirs(j("docs", "sub", "profundo"))
    put(j("leeme.txt"), b"Hola desde Btrfs\n")
    put(j("vacio.dat"), b"")
    put(j("ñandú año.txt"), "texto con acentos: áéíóú ñ\n".encode())
    put(j("Informe anual 2024.pdf"), data(1, 4095))
    put(j("bloque.bin"), data(2, 4096))
    put(j("aleatorio.bin"), data(3, 1 << 20))
    put(j("texto grande.txt"), text(3 << 20))
    put(j("docs", "carta.txt"), text(5000))
    put(j("docs", "sub", "profundo", "hondo.bin"), data(4, 70000))
    os.makedirs(j("muchos"))
    for i in range(400):
        put(j("muchos", f"fichero numero {i}.txt"), f"contenido {i}\n".encode() * (i % 7 + 1))
    # Disperso: datos, hueco de 10 MiB, datos y cola sin escribir.
    with open(j("disperso.bin"), "wb") as f:
        f.write(data(5, 10000))
        f.seek(10 << 20)
        f.write(data(6, 5000))
        f.truncate(12 << 20)
    # Reservas: entera sin escribir y parcialmente escrita.
    run("fallocate", "-l", "1M", j("reservado.bin"))
    run("fallocate", "-l", "1M", j("reservado parcial.bin"))
    with open(j("reservado parcial.bin"), "r+b") as f:
        f.seek(300000)
        f.write(data(7, 9000))
    # nodatacow (y por tanto sin checksums): atributo C sobre un fichero vacío.
    open(j("sin checksum.bin"), "wb").close()
    run("chattr", "+C", j("sin checksum.bin"))
    with open(j("sin checksum.bin"), "ab") as f:
        f.write(data(8, 200000))
    os.link(j("aleatorio.bin"), j("docs", "enlace duro.bin"))
    os.symlink("docs/carta.txt", j("enlace simbolico"))
    os.mkfifo(j("tuberia"))
    # Subvolúmenes, anidado e instantáneas.
    run("btrfs", "subvolume", "create", j("vol1"))
    put(j("vol1", "dentro.txt"), text(20000))
    put(j("vol1", "cambia.bin"), data(9, 50000))
    put(j("vol1", "se borra.bin"), data(10, 30000))
    run("btrfs", "subvolume", "create", j("vol1", "anidado"))
    put(j("vol1", "anidado", "n.bin"), data(11, 12345))
    os.makedirs(j("snaps"))
    run("btrfs", "subvolume", "snapshot", "-r", j("vol1"), j("snaps", "vol1-ro"))
    run("btrfs", "subvolume", "snapshot", j("vol1"), j("snaps", "vol1-rw"))
    put(j("snaps", "vol1-rw", "cambia.bin"), data(12, 60000))
    os.remove(j("vol1", "se borra.bin"))
    run("btrfs", "subvolume", "create", j("otro"))
    put(j("otro", "x.txt"), b"x\n")
    run("btrfs", "subvolume", "set-default", j("vol1"))
    sync(m)
    # Borrado después de una transacción: debe seguir en una raíz de respaldo.
    late = data(13, 40000)
    put(j("borrado tarde.bin"), late)
    sync(m)
    os.remove(j("borrado tarde.bin"))
    sync(m)
    with open(intent, "w", encoding="utf-8") as f:
        f.write(f"/borrado tarde.bin\t{hashlib.sha256(late).hexdigest()}\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
