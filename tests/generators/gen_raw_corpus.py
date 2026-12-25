#!/usr/bin/env python3
"""Generador determinista del corpus sintético de la búsqueda RAW (issue #84, INV-02 §9.1).

Uso: python -I -X utf8 tests/generators/gen_raw_corpus.py <directorio de salida>

Escribe `raw_corpus.bin` (imagen de sectores de 512 bytes) y `raw_corpus.tsv` (manifiesto con la
verdad). Los ficheros se construyen desde las especificaciones públicas con la biblioteca estándar
de Python (zlib y crc32 para PNG, zipfile para ZIP y OOXML, wave para WAV; JPEG, GIF, PDF, CFB,
ISO BMFF y AVI escritos a mano según su especificación), sin compartir código con MemRescue: el
manifiesto es el oráculo independiente (INV-02 §9.2, punto 1).

Escenarios: ficheros contiguos de cada formato separados por relleno pseudoaleatorio, un PNG
sobrescrito por un JPEG (solapados), un ZIP truncado al final de la imagen, sectores ilegibles en
la cabecera de un PNG, a mitad de un JPEG (no saltable) y dentro del mdat de un MP4 (saltable),
cabeceras falsas que el validador debe rechazar y un GIF no alineado que solo aparece en modo
byte.

Manifiesto (TSV, una línea por elemento):
  image   <fichero> <tamaño de sector>
  bad     <LBA>                      sector que la prueba simula ilegible
  file    <tipo> <ext> <desplazamiento> <longitud> <sha256|-> <marca> <estado> <fragmentado 0/1> <modos>
  absent  <desplazamiento> <motivo> <modos>    no debe aparecer ningún resultado que empiece aquí
<modos>: «sector,byte», «sector» o «byte».
"""
from __future__ import annotations

import hashlib
import io
import random
import struct
import sys
import wave
import zipfile
import zlib
from pathlib import Path

SS = 512
RNG = random.Random(20261203)

KNOWN_PREFIXES = [
    b"\xff\xd8\xff", b"\x89PNG", b"GIF8", b"%PDF-", b"PK\x03\x04", b"\xd0\xcf\x11\xe0", b"RIFF",
]
KNOWN_AT4 = [b"ftyp", b"moov", b"mdat", b"wide"]


def noise(n: int) -> bytes:
    """Relleno pseudoaleatorio sin firmas en ningún inicio de sector."""
    b = bytearray(RNG.getrandbits(8) for _ in range(n))
    for i in range(n):
        # Rompe cualquier «%PDF-», «%%EOF» o prefijo conocido que salga por azar.
        for p in KNOWN_PREFIXES + [b"%%EOF"]:
            if b[i:i + len(p)] == p:
                b[i] ^= 0x01
    return bytes(b)


# --- PNG (W3C PNG §5.2, §5.3, §11.2) -------------------------------------------------------------

def png_chunk(ty: bytes, data: bytes) -> bytes:
    return struct.pack(">I", len(data)) + ty + data + struct.pack(">I", zlib.crc32(ty + data) & 0xFFFFFFFF)


def make_png(w: int, h: int, idat_split: int = 0) -> tuple[bytes, list[tuple[int, int]]]:
    raw = b"".join(b"\x00" + bytes(RNG.getrandbits(8) for _ in range(w * 3)) for _ in range(h))
    comp = zlib.compress(raw, 9)
    out = b"\x89PNG\r\n\x1a\n" + png_chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0))
    chunks = []
    parts = [comp] if not idat_split else [comp[i:i + idat_split] for i in range(0, len(comp), idat_split)]
    for p in parts:
        start = len(out)
        out += png_chunk(b"IDAT", p)
        chunks.append((start, len(out)))
    out += png_chunk(b"IEND", b"")
    return out, chunks


# --- JPEG (ITU-T T.81 anexo B, JFIF 1.02, Exif APP1) ---------------------------------------------

def seg(marker: int, body: bytes) -> bytes:
    return bytes([0xFF, marker]) + struct.pack(">H", len(body) + 2) + body


def make_jpeg(scan_len: int, thumb: bool = False) -> bytes:
    out = b"\xff\xd8" + seg(0xE0, b"JFIF\x00\x01\x02\x00\x00\x01\x00\x01\x00\x00")
    if thumb:
        out += seg(0xE1, b"Exif\x00\x00" + make_jpeg(300))
    out += seg(0xDB, b"\x00" + bytes(range(1, 65)))
    out += seg(0xC0, bytes([8, 0, 16, 0, 16, 1, 1, 0x11, 0]))
    # Tablas de Huffman DC y AC mínimas.
    out += seg(0xC4, b"\x00" + bytes([1] + [0] * 15) + b"\x00")
    out += seg(0xC4, b"\x10" + bytes([1] + [0] * 15) + b"\x00")
    out += seg(0xFE, b"MemRescue corpus RAW")
    out += seg(0xDA, bytes([1, 1, 0x00, 0, 63, 0]))
    data = bytearray()
    for i in range(scan_len):
        v = RNG.getrandbits(8)
        data.append(v)
        if v == 0xFF:
            data.append(0x00)  # relleno de T.81 B.1.1.5
        if i % 1000 == 999:
            data += bytes([0xFF, 0xD0 + (i // 1000) % 8])  # RSTn
    return out + bytes(data) + b"\xff\xd9"


# --- GIF89a ---------------------------------------------------------------------------------------

def make_gif(frames: int) -> bytes:
    out = b"GIF89a" + struct.pack("<HHBBB", 16, 16, 0x81, 0, 0) + bytes(RNG.getrandbits(8) for _ in range(12))
    for _ in range(frames):
        out += b"\x21\xf9\x04\x00\x05\x00\x00\x00"
        out += b"\x2c" + struct.pack("<HHHHB", 0, 0, 16, 16, 0) + b"\x02"
        for _ in range(3):
            out += b"\xff" + bytes(RNG.getrandbits(8) for _ in range(255))
        out += b"\x10" + bytes(RNG.getrandbits(8) for _ in range(16)) + b"\x00"
    return out + b"\x3b"


# --- PDF (ISO 32000-1 §7.5) con una actualización incremental --------------------------------------

def make_pdf() -> bytes:
    body = b"%PDF-1.4\n%\xe2\xe3\xcf\xd3\n"
    objs = [
        b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n",
        b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n",
        b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] >>\nendobj\n",
    ]
    offs = []
    for o in objs:
        offs.append(len(body))
        body += o
    xref = len(body)
    body += b"xref\n0 4\n0000000000 65535 f \n" + b"".join(b"%010d 00000 n \n" % o for o in offs)
    body += b"trailer\n<< /Size 4 /Root 1 0 R >>\nstartxref\n%d\n%%%%EOF\n" % xref
    # Actualización incremental: segundo %%EOF (el primero truncaría).
    o4 = len(body)
    body += b"4 0 obj\n<< /Producer (MemRescue) >>\nendobj\n" + b"stream-padding " * 40 + b"\n"
    x2 = len(body)
    body += b"xref\n4 1\n%010d 00000 n \ntrailer\n<< /Size 5 /Root 1 0 R /Prev %d >>\nstartxref\n%d\n%%%%EOF\n" % (o4, xref, x2)
    return body


def make_pdf_image(linear: bool) -> bytes:
    """PDF con una imagen DCTDecode (un JPEG completo) alineada a sector (§7.4.8). Linealizado
    (anexo F): %%EOF de la primera página al inicio y startxref final a su sección de referencias."""
    body = b"%PDF-1.5\n"
    first = 0
    if linear:
        body += b"1 0 obj\n<< /Linearized 1 /L %010d /O 3 /E 900 /N 1 /T 900 >>\nendobj\n" % 0
        first = len(body)
        body += b"xref\n0 1\n0000000000 65535 f \ntrailer\n<< /Size 9 >>\nstartxref\n0\n%%EOF\n"
    jpg = make_jpeg(3000)
    head = b"5 0 obj\n<< /Type /XObject /Subtype /Image /Filter /DCTDecode /Length %d >>\nstream\n" % len(jpg)
    pad = 1024 - len(body) - len(head) - 2
    body += b"%" + b"-" * pad + b"\n" + head
    assert len(body) == 1024
    body += jpg + b"\nendstream\nendobj\n"
    x = len(body)
    body += b"xref\n5 1\n%010d 00000 n \ntrailer\n<< /Size 6 >>\nstartxref\n%d\n%%%%EOF\n" % (
        1024 - len(head), first if linear else x)
    if linear:
        body = body.replace(b"/L %010d" % 0, b"/L %010d" % len(body))
    return body


# --- ZIP y OOXML con zipfile ----------------------------------------------------------------------

def make_zip(entries: list[tuple[str, bytes, int]]) -> tuple[bytes, list[int]]:
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w") as z:
        for name, data, method in entries:
            info = zipfile.ZipInfo(name, date_time=(2026, 12, 3, 12, 0, 0))
            info.compress_type = method
            z.writestr(info, data)
    raw = buf.getvalue()
    with zipfile.ZipFile(io.BytesIO(raw)) as z:
        assert z.testzip() is None
        offsets = [i.header_offset for i in z.infolist()]
    return raw, offsets


def make_docx() -> bytes:
    raw, _ = make_zip([
        ("[Content_Types].xml", b'<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"/>', zipfile.ZIP_DEFLATED),
        ("_rels/.rels", b"<Relationships/>", zipfile.ZIP_DEFLATED),
        ("word/document.xml", b"<w:document>" + b"texto " * 300 + b"</w:document>", zipfile.ZIP_DEFLATED),
    ])
    return raw


# --- CFB versión 3 ([MS-CFB] §2.2, §2.3, §2.6) -----------------------------------------------------

def make_cfb(stream: str, data_sectors: int) -> bytes:
    free, end, fatsect = 0xFFFFFFFF, 0xFFFFFFFE, 0xFFFFFFFD
    hdr = bytearray(512)
    hdr[0:8] = bytes.fromhex("D0CF11E0A1B11AE1")
    struct.pack_into("<HHHHH", hdr, 0x18, 0x3E, 3, 0xFFFE, 9, 6)
    struct.pack_into("<I", hdr, 0x2C, 1)       # sectores de FAT
    struct.pack_into("<I", hdr, 0x30, 1)       # primer sector del directorio
    struct.pack_into("<I", hdr, 0x38, 4096)    # corte del mini flujo
    struct.pack_into("<I", hdr, 0x3C, end)     # mini FAT
    struct.pack_into("<I", hdr, 0x44, end)     # DIFAT
    for i in range(109):
        struct.pack_into("<I", hdr, 0x4C + 4 * i, free)
    struct.pack_into("<I", hdr, 0x4C, 0)
    fat = [free] * 128
    fat[0], fat[1] = fatsect, end
    for i in range(data_sectors):
        fat[2 + i] = end if i == data_sectors - 1 else 3 + i
    def entry(name: str, kind: int, start: int = 0, size: int = 0) -> bytes:
        e = bytearray(128)
        u = name.encode("utf-16-le")
        e[0:len(u)] = u
        struct.pack_into("<HB", e, 64, len(u) + 2, kind)
        struct.pack_into("<I", e, 116, start)
        struct.pack_into("<Q", e, 120, size)
        return bytes(e)
    d = entry("Root Entry", 5, end) + entry(stream, 2, 2, data_sectors * 512)
    d = d.ljust(512, b"\0")
    data = bytes(RNG.getrandbits(8) for _ in range(512 * data_sectors))
    return bytes(hdr) + struct.pack("<128I", *fat) + d + data


# --- ISO BMFF (ISO/IEC 14496-12 §4.2) --------------------------------------------------------------

def box(ty: bytes, body: bytes) -> bytes:
    return struct.pack(">I", len(body) + 8) + ty + body


def make_mp4(mdat: int, large: bool = False) -> tuple[bytes, int]:
    out = box(b"ftyp", b"isom\x00\x00\x02\x00isomiso2mp41")
    out += box(b"moov", box(b"mvhd", bytes(100)) + bytes(RNG.getrandbits(8) for _ in range(200)))
    mdat_data_start = len(out) + (16 if large else 8)
    payload = bytes(RNG.getrandbits(8) for _ in range(mdat))
    if large:
        out += struct.pack(">I", 1) + b"mdat" + struct.pack(">Q", mdat + 16) + payload
    else:
        out += box(b"mdat", payload)
    out += box(b"free", bytes(24))
    return out, mdat_data_start


# --- RIFF: WAV con el módulo wave y AVI a mano -----------------------------------------------------

def make_wav(frames: int) -> bytes:
    buf = io.BytesIO()
    with wave.open(buf, "wb") as w:
        w.setnchannels(1)
        w.setsampwidth(2)
        w.setframerate(8000)
        w.writeframes(bytes(RNG.getrandbits(8) for _ in range(frames * 2)))
    return buf.getvalue()


def riff_chunk(cid: bytes, body: bytes) -> bytes:
    return cid + struct.pack("<I", len(body)) + body + (b"\0" if len(body) % 2 else b"")


def make_avi() -> bytes:
    hdrl = b"hdrl" + riff_chunk(b"avih", bytes(56))
    movi = b"movi" + b"".join(riff_chunk(b"00dc", bytes(RNG.getrandbits(8) for _ in range(301))) for _ in range(5))
    body = b"AVI " + riff_chunk(b"LIST", hdrl) + riff_chunk(b"LIST", movi) + riff_chunk(b"idx1", bytes(80))
    return b"RIFF" + struct.pack("<I", len(body)) + body


# --- Imagen ----------------------------------------------------------------------------------------

class Image:
    def __init__(self) -> None:
        self.data = bytearray()
        self.lines: list[str] = []

    def gap(self, sectors_min: int = 1, sectors_max: int = 3) -> None:
        """Relleno hasta el siguiente inicio de sector más 1 a 3 sectores de ruido."""
        pad = (-len(self.data)) % SS
        self.data += noise(pad + SS * RNG.randint(sectors_min, sectors_max))

    def put(self, ty: str, ext: str, blob: bytes, mark: str, state: str, frag: int = 0,
            modes: str = "sector,byte", length: int | None = None, sha: bool = True) -> int:
        assert len(self.data) % SS == 0
        off = len(self.data)
        self.data += blob
        n = len(blob) if length is None else length
        digest = hashlib.sha256(bytes(self.data[off:off + n])).hexdigest() if sha else "-"
        self.lines.append(f"file\t{ty}\t{ext}\t{off}\t{n}\t{digest}\t{mark}\t{state}\t{frag}\t{modes}")
        return off


def build(out: Path) -> None:
    img = Image()
    bad: list[int] = []
    img.gap()
    img.put("png", "png", make_png(40, 30)[0], "fin_verificado", "integro")
    img.gap()
    img.put("jpeg", "jpg", make_jpeg(6000, thumb=True), "fin_verificado", "integro")
    img.gap()
    img.put("gif", "gif", make_gif(3), "fin_verificado", "integro")
    img.gap()
    img.put("pdf", "pdf", make_pdf(), "fin_verificado", "integro")
    for linear in (False, True):
        img.gap()
        img.put("pdf", "pdf", make_pdf_image(linear), "fin_verificado", "integro")
    img.gap()
    z, _ = make_zip([
        ("leeme.txt", b"MemRescue " * 200, zipfile.ZIP_STORED),
        ("datos/aleatorio.bin", bytes(RNG.getrandbits(8) for _ in range(3000)), zipfile.ZIP_STORED),
        ("comprimido.txt", b"abc" * 2000, zipfile.ZIP_DEFLATED),
    ])
    img.put("zip", "zip", z, "fin_verificado", "integro")
    img.gap()
    img.put("zip", "docx", make_docx(), "fin_verificado", "integro")
    img.gap()
    img.put("ole", "doc", make_cfb("WordDocument", 6), "fin_verificado", "integro")
    img.gap()
    img.put("mp4", "mp4", make_mp4(7000)[0], "tamano_estimado", "integro_no_verificable")
    img.gap()
    img.put("mp4", "mp4", make_mp4(5000, large=True)[0], "tamano_estimado", "integro_no_verificable")
    img.gap()
    img.put("wav", "wav", make_wav(3000), "fin_verificado", "integro")
    img.gap()
    img.put("avi", "avi", make_avi(), "fin_verificado", "integro")
    img.gap()

    # Solapados: un JPEG escrito 2048 bytes después del inicio de un PNG sobrescribe su cola. El
    # PNG es coherente hasta el primer trozo IDAT que toca la zona sobrescrita.
    p, chunks = make_png(60, 60, idat_split=600)
    cut = 2048
    coherent = next(cs for cs, ce in chunks if ce + 0 > cut)
    poff = len(img.data)
    img.data += p[:cut]
    img.lines.append(
        f"file\tpng\tpng\t{poff}\t{coherent}\t{hashlib.sha256(p[:coherent]).hexdigest()}"
        f"\ttamano_estimado\tintegro_no_verificable\t1\tsector,byte"
    )
    img.put("jpeg", "jpg", make_jpeg(4000), "fin_verificado", "integro")
    img.gap()

    # Cabecera de PNG ilegible: no se encuentra (inicio no verificable).
    off = img.put("png", "png", make_png(20, 20)[0], "-", "-")
    img.lines[-1] = f"absent\t{off}\tcabecera_ilegible\tsector,byte"
    bad.append(off // SS)
    img.gap()

    # JPEG con un sector ilegible en los datos entrópicos (no saltable): el tamaño pasa a la
    # siguiente firma fiable (el PNG que va detrás) y los datos quedan parciales.
    joff = len(img.data)
    jb = make_jpeg(9000)
    img.data += jb
    bad.append(joff // SS + 6)
    img.gap()
    noff = len(img.data)
    img.lines.append(f"file\tjpeg\tjpg\t{joff}\t{noff - joff}\t-\tsin_fin\tparcial\t0\tsector,byte")
    img.put("png", "png", make_png(16, 16)[0], "fin_verificado", "integro")
    img.gap()

    # MP4 con un sector ilegible dentro de mdat (saltable): tamaño exacto, datos parciales.
    m, mstart = make_mp4(9000)
    moff = img.put("mp4", "mp4", m, "tamano_estimado", "parcial", sha=False)
    bad.append((moff + mstart + 4000) // SS)
    img.gap()

    # Cabeceras falsas seguidas de basura: el validador las rechaza.
    fakes = [
        b"\x89PNG\r\n\x1a\n" + b"\x00\x00\x00\x0dIHDR" + b"\x00" * 17,   # IHDR con CRC erróneo
        b"PK\x03\x04" + bytes(26),                                       # nombre vacío
        bytes.fromhex("D0CF11E0A1B11AE1") + bytes(504),                  # versión 0
        b"\xff\xd8\xff\xe0\x00\x10" + bytes(14) + b"\x00\x00",          # segundo marcador imposible
        b"GIF89a\x00\x00\x00\x00" + bytes(10),                           # pantalla de tamaño 0
        b"RIFF\x02\x00\x00\x00WAVE" + bytes(8),                          # tamaño imposible
        b"\x00\x00\x00\x07ftypisom" + bytes(8),                          # caja ftyp de 7 bytes
    ]
    for f in fakes:
        off = len(img.data)
        img.data += f + noise(SS - len(f))
        img.lines.append(f"absent\t{off}\tcabecera_falsa\tsector,byte")
    img.gap()

    # GIF no alineado: solo en modo byte.
    gpos = len(img.data) + 100
    img.data += noise(100)
    g = make_gif(2)
    img.data += g
    img.lines.append(f"file\tgif\tgif\t{gpos}\t{len(g)}\t{hashlib.sha256(g).hexdigest()}\tfin_verificado\tintegro\t0\tbyte")
    img.gap()

    # ZIP truncado al final de la imagen: coherente hasta la cabecera local de la entrada cortada.
    z, offs = make_zip([
        ("a.bin", bytes(RNG.getrandbits(8) for _ in range(2000)), zipfile.ZIP_STORED),
        ("b.bin", bytes(RNG.getrandbits(8) for _ in range(4000)), zipfile.ZIP_STORED),
        ("c.bin", bytes(RNG.getrandbits(8) for _ in range(4000)), zipfile.ZIP_STORED),
    ])
    zoff = len(img.data)
    cut_at = ((zoff + offs[1] + 30 + 5 + 1000) // SS) * SS  # dentro de los datos de b.bin
    img.data += z
    del img.data[cut_at:]
    assert zoff + offs[1] + 35 < cut_at < zoff + offs[2]
    img.lines.append(
        f"file\tzip\tzip\t{zoff}\t{offs[1]}\t{hashlib.sha256(z[:offs[1]]).hexdigest()}"
        f"\ttamano_estimado\tintegro_no_verificable\t1\tsector,byte"
    )
    assert len(img.data) % SS == 0

    out.mkdir(parents=True, exist_ok=True)
    (out / "raw_corpus.bin").write_bytes(bytes(img.data))
    lines = [f"image\traw_corpus.bin\t{SS}"] + [f"bad\t{b}" for b in bad] + img.lines
    (out / "raw_corpus.tsv").write_text("\n".join(lines) + "\n", encoding="utf-8")
    print(f"{len(img.data)} bytes, {sum(1 for l in img.lines if l.startswith('file'))} ficheros, {len(bad)} sectores ilegibles")


if __name__ == "__main__":
    if len(sys.argv) != 2:
        print(__doc__)
        sys.exit(2)
    build(Path(sys.argv[1]))
