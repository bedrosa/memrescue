#!/usr/bin/env bash
# Genera el corpus EWF (E01) en un ejecutor Linux desechable (GitHub Actions, workflow ewf-corpus.yml,
# issue #97, ADR-041). Nunca se ejecuta en el equipo del desarrollador.
#
# Uso: bash tests/generators/ewf/generate.sh <directorio_salida>
#
# Necesita: ewfacquire, ewfverify, ewfexport y ewfinfo (paquete ewf-tools de Ubuntu) y python3.
# Los volcados de entrada son deterministas (gen_inputs.py); las imágenes EWF no lo son byte a byte
# (ewfacquire guarda la fecha de adquisición y el identificador del conjunto de segmentos), así que
# la verdad del corpus es semántica: el SHA-256 del contenido, que debe coincidir con el de la entrada
# y con la exportación a RAW de ewfexport.
#
# Salida: <dir>/images/<caso>/<caso>.E01 (.E02…), <dir>/inputs/*.raw, <dir>/oracle/<caso>.* (salida de
# las herramientas) y <dir>/cases.txt (una línea por caso con sus parámetros).
set -euo pipefail

OUT=${1:?uso: generate.sh <directorio_salida>}
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
mkdir -p "$OUT/images" "$OUT/inputs" "$OUT/oracle"
OUT=$(cd "$OUT" && pwd)

python3 -I "$HERE/gen_inputs.py" "$OUT/inputs"

# Sintaxis de la compresión: las versiones recientes de ewfacquire aceptan «método:nivel».
if ewfacquire -h 2>&1 | grep -q "method:level"; then
  comp() { echo "deflate:$1"; }
else
  comp() { echo "$1"; }
fi

: > "$OUT/cases.txt"
# case <nombre> <entrada> <formato> <compresión> <sectores_por_trozo> <bytes_por_sector> <tamaño_segmento> <resumen_extra>
case_() {
  local name=$1 input=$2 format=$3 level=$4 spc=$5 bps=$6 seg=$7 digest=$8
  local dir="$OUT/images/$name"
  mkdir -p "$dir"
  local args=(-u -q -t "$dir/$name" -f "$format" -c "$(comp "$level")" -b "$spc" -P "$bps"
    -C "Caso 97" -D "Corpus EWF de MemRescue ($name)" -e "Examinador de prueba"
    -E "Prueba $name" -N "Notas del caso $name" -m fixed -M physical)
  if [ "$seg" != "-" ]; then args+=(-S "$seg"); fi
  if [ "$digest" != "-" ]; then args+=(-d "$digest"); fi
  echo "== ewfacquire $name: ${args[*]} $OUT/inputs/$input.raw"
  ewfacquire "${args[@]}" "$OUT/inputs/$input.raw" > "$OUT/oracle/$name.acquire.txt" 2>&1 || {
    cat "$OUT/oracle/$name.acquire.txt"; echo "ewfacquire falló en $name" >&2; exit 1; }
  ls -l "$dir"
  echo "$name $input $format $level $spc $bps $seg $digest" >> "$OUT/cases.txt"
}

# Formatos E01 (EWF versión 1) que escribe ewfacquire, niveles de compresión, tamaños de trozo y de
# sector, y conjuntos de varios segmentos.
case_ e6-best      mixed-3m  encase6 best        64  512  -        sha1
case_ e6-fast-b128 mixed-3m  encase6 fast        128 512  -        -
case_ e6-none      mixed-3m  encase6 none        64  512  -        sha1
case_ e6-empty     sparse-2m encase6 empty-block 64  512  -        -
case_ e6-b16       mixed-3m  encase6 best        16  512  -        -
case_ e6-4k        mixed-3m  encase6 fast        64  4096 -        sha1
case_ e5-best      mixed-3m  encase5 best        64  512  -        -
case_ e4-fast      mixed-3m  encase4 fast        64  512  -        -
case_ e2-fast      mixed-3m  encase2 fast        64  512  -        -
case_ e7-best      mixed-3m  encase7 best        64  512  -        sha1
case_ ftk-best     mixed-3m  ftk     best        64  512  -        -
case_ linen6-fast  mixed-3m  linen6  fast        64  512  -        -
case_ multi-fast   mixed-12m encase6 fast        64  512  1048576  sha1
case_ multi-none   random-6m encase6 none        64  512  1048576  -
case_ multi-e5     random-6m encase5 best        64  512  2097152  -
