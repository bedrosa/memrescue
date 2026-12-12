#!/usr/bin/env python3
"""Variantes dañadas del corpus EWF (issue #97) y reacción del oráculo (ewfverify).

Uso: python3 -I -X utf8 make_damaged.py <directorio_del_corpus>

Sitúa cada alteración con el lector independiente ewf_layout.py (no con MemRescue), copia el
conjunto de segmentos a <dir>/damaged/<caso>/ y lo altera. Escribe <dir>/damaged/damaged.txt con
lo que se espera del lector de MemRescue en cada caso:
  - trozos dañados (bad_chunks): ilegibles en ambos modos; el resto, idéntico a la entrada;
  - tabla dañada con table2 intacta: se abre en modo estricto con los mismos datos;
  - ambas tablas dañadas: estricto falla; tolerante, los trozos de esa tabla son ilegibles;
  - segmento truncado o ausente: estricto falla; tolerante, ilegible desde first_lost_chunk;
  - segmentos intercambiados y volumen dañado: fallan en ambos modos.
Exige que ewfverify rechace las variantes con trozos dañados (prueba de que el daño es real).
"""
from __future__ import annotations

import shutil
import subprocess
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from ewf_layout import DESCRIPTOR, chunk_spans, read_segment  # noqa: E402


def segments_of(case_dir: Path) -> list[Path]:
    return sorted(p for p in case_dir.iterdir() if p.suffix.upper().startswith(".E"))


def copy_case(out: Path, src: str, name: str) -> list[Path]:
    dst = out / "damaged" / name
    if dst.exists():
        shutil.rmtree(dst)
    dst.mkdir(parents=True)
    files = []
    for p in segments_of(out / "images" / src):
        q = dst / (name + p.suffix)
        shutil.copyfile(p, q)
        files.append(q)
    return files


def flip(path: Path, offset: int) -> None:
    data = bytearray(path.read_bytes())
    data[offset] ^= 0x5A
    path.write_bytes(bytes(data))


def primary_tables(files: list[Path]):
    """(segmento, tabla, primer trozo global) de las tablas principales, en orden."""
    out, first = [], 0
    for i, f in enumerate(files):
        seg = read_segment(f, i)
        for t in seg.tables:
            if t.kind == "table":
                out.append((i, t, first))
                first += len(t.entries)
    return out


def ewfverify(first: Path) -> int:
    r = subprocess.run(["ewfverify", "-q", str(first)], capture_output=True, text=True)
    (first.parent / "ewfverify.txt").write_text(r.stdout + r.stderr, encoding="utf-8")
    return r.returncode


def main() -> int:
    out = Path(sys.argv[1]).resolve()
    lines: list[str] = []

    def record(name: str, kind: str, src: str, files: list[Path], **kv) -> None:
        code = ewfverify(files[0])
        lines.append(f"[{name}]")
        lines.append(f"kind={kind}")
        lines.append(f"from={src}")
        lines.append("files=" + ",".join(f"damaged/{name}/{f.name}" for f in files if f.exists()))
        for k, v in kv.items():
            lines.append(f"{k}={v}")
        lines.append(f"ewfverify_exit={code}")
        lines.append("")
        print(f"{name}: {kind} {kv} ewfverify={code}")
        if kind == "bad_chunks" and code == 0:
            raise SystemExit(f"ewfverify no detecta el daño de {name}")

    # 1-2. Un trozo comprimido y uno sin comprimir alterados en el centro.
    for name, src, want_comp in (("dmg-chunk-comp", "e6-best", True), ("dmg-chunk-raw", "e6-none", False)):
        files = copy_case(out, src, name)
        tables = primary_tables(files)
        picked = None
        for seg, t, first in tables:
            spans = chunk_spans(t)
            for j in range(len(spans) // 2, len(spans)):
                if spans[j][2] == want_comp and spans[j][1] - spans[j][0] > 64:
                    picked = (seg, spans[j], first + j)
                    break
            if picked:
                break
        assert picked, f"{name}: no hay trozo adecuado"
        seg, (a, b, _), k = picked
        flip(files[seg], (a + b) // 2)
        record(name, "bad_chunks", src, files, bad_chunks=k)

    # 3. Tabla principal alterada con table2 intacta: mismos datos en modo estricto.
    files = copy_case(out, "e6-best", "dmg-table")
    seg, t, _ = primary_tables(files)[0]
    flip(files[seg], t.offset + DESCRIPTOR + 24 + 8)
    record("dmg-table", "mirror", "e6-best", files)

    # 4. Tabla y table2 alteradas: estricto falla; tolerante, sus trozos ilegibles.
    files = copy_case(out, "e6-best", "dmg-both-tables")
    seg, t, first = primary_tables(files)[0]
    mirror = [m for m in read_segment(files[seg], seg).tables if m.kind == "table2"][0]
    flip(files[seg], t.offset + DESCRIPTOR + 24 + 8)
    flip(files[seg], mirror.offset + DESCRIPTOR + 24 + 8)
    record("dmg-both-tables", "lost_table", "e6-best", files,
           lost_chunks=f"{first}:{len(t.entries)}")

    # 5. Último segmento truncado al 60 %.
    files = copy_case(out, "multi-fast", "dmg-truncated")
    last = files[-1]
    data = last.read_bytes()
    last.write_bytes(data[: len(data) * 6 // 10])
    kept = sum(len(t.entries) for _, t, _ in primary_tables(files))
    record("dmg-truncated", "lost_tail", "multi-fast", files, first_lost_chunk=kept)

    # 6. Último segmento ausente.
    files = copy_case(out, "multi-fast", "dmg-missing")
    files[-1].unlink()
    kept_files = files[:-1]
    kept = sum(len(t.entries) for _, t, _ in primary_tables(kept_files))
    record("dmg-missing", "missing_segment", "multi-fast", kept_files, first_lost_chunk=kept)

    # 7. Segmentos 2 y 3 intercambiados (los nombres no cambian).
    files = copy_case(out, "multi-fast", "dmg-swapped")
    assert len(files) >= 3, "multi-fast necesita al menos 3 segmentos"
    b2, b3 = files[1].read_bytes(), files[2].read_bytes()
    files[1].write_bytes(b3)
    files[2].write_bytes(b2)
    record("dmg-swapped", "wrong_order", "multi-fast", files)

    # 8. Sección de volumen alterada (estructura crítica).
    files = copy_case(out, "e6-best", "dmg-volume")
    vol = [s for s in read_segment(files[0], 0).sections if s.kind in ("volume", "disk")][0]
    flip(files[0], vol.offset + DESCRIPTOR + 8)
    record("dmg-volume", "critical", "e6-best", files)

    (out / "damaged" / "damaged.txt").write_text("\n".join(lines), encoding="utf-8")
    return 0


if __name__ == "__main__":
    sys.exit(main())
