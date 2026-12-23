"""Genera la tabla de descomposición canónica de HFS+ (`core/mr-fs-hfsplus/src/decomp_table.rs`).

Uso: python -I -X utf8 tests/generators/hfsplus/gen_decomposition.py [salida.rs]

Fuente: la base de datos Unicode 3.2.0 que trae la biblioteca estándar de Python
(`unicodedata.ucd_3_2_0`, congelada en todas las versiones de Python 3), que es la versión de Unicode
que Apple fija para los nombres de HFS+ desde Mac OS X 10.3 (Apple, Technical Note TN1150, «Unicode
Subtleties» y «Canonical Decomposition»). Reglas de TN1150 aplicadas:

- Descomposición canónica completa (NFD) de cada carácter del plano básico (BMP).
- No se descomponen U+2000..U+2FFF, U+F900..U+FAFF (ni U+2F800..U+2FAFF, fuera del BMP).
- Las sílabas Hangul (U+AC00..U+D7A3) se descomponen de forma algorítmica en el código y no van en
  la tabla.

La salida es determinista (orden por punto de código) y va marcada con `#[rustfmt::skip]`: el
workflow `hfsplus-corpus.yml` la regenera y la compara byte a byte con la versionada.
"""

import sys
import unicodedata

UCD = unicodedata.ucd_3_2_0
EXCLUDED = ((0x2000, 0x2FFF), (0xF900, 0xFAFF))
HANGUL = (0xAC00, 0xD7A3)


def excluded(cp: int) -> bool:
    return any(a <= cp <= b for a, b in EXCLUDED) or HANGUL[0] <= cp <= HANGUL[1]


def units(s: str) -> list[int]:
    b = s.encode("utf-16-be")
    return [int.from_bytes(b[i : i + 2], "big") for i in range(0, len(b), 2)]


def table() -> list[tuple[int, list[int]]]:
    out = []
    for cp in range(0x10000):
        if 0xD800 <= cp <= 0xDFFF or excluded(cp):
            continue
        d = UCD.normalize("NFD", chr(cp))
        if d != chr(cp):
            u = units(d)
            if any(0xD800 <= x <= 0xDFFF for x in u):
                raise SystemExit(f"U+{cp:04X}: descomposición fuera del BMP")
            out.append((cp, u))
    return out


def wrap(values: list[str], indent: str = "    ", width: int = 100) -> str:
    lines, cur = [], indent
    for v in values:
        piece = v + ","
        if len(cur) + len(piece) + 1 > width and cur.strip():
            lines.append(cur.rstrip())
            cur = indent
        cur += piece + " "
    if cur.strip():
        lines.append(cur.rstrip())
    return "\n".join(lines)


def render() -> str:
    t = table()
    keys = [f"0x{cp:04X}" for cp, _ in t]
    index, data = [0], []
    for _, u in t:
        data.extend(u)
        index.append(len(data))
    if len(data) > 0xFFFF:
        raise SystemExit("demasiadas unidades para índices de 16 bits")
    return (
        "// Generado por tests/generators/hfsplus/gen_decomposition.py a partir de Unicode 3.2.0\n"
        "// (unicodedata.ucd_3_2_0). No editar a mano: regenerar con el script.\n"
        "//\n"
        f"// {len(t)} caracteres del BMP con descomposición canónica (sin U+2000..U+2FFF,\n"
        "// U+F900..U+FAFF ni sílabas Hangul, que se descomponen en el código).\n"
        "\n"
        "/// Puntos de código con descomposición, en orden creciente.\n"
        "#[rustfmt::skip]\n"
        f"pub(crate) static KEYS: [u16; {len(t)}] = [\n{wrap(keys)}\n];\n"
        "\n"
        "/// `UNITS[INDEX[i]..INDEX[i + 1]]` es la descomposición de `KEYS[i]`.\n"
        "#[rustfmt::skip]\n"
        f"pub(crate) static INDEX: [u16; {len(index)}] = [\n{wrap([str(i) for i in index])}\n];\n"
        "\n"
        "/// Unidades UTF-16 de todas las descomposiciones, concatenadas.\n"
        "#[rustfmt::skip]\n"
        f"pub(crate) static UNITS: [u16; {len(data)}] = [\n{wrap([f'0x{u:04X}' for u in data])}\n];\n"
    )


def main() -> int:
    text = render()
    if len(sys.argv) > 1:
        with open(sys.argv[1], "w", encoding="utf-8", newline="\n") as f:
            f.write(text)
    else:
        sys.stdout.write(text)
    return 0


if __name__ == "__main__":
    sys.exit(main())
