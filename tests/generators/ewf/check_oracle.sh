#!/usr/bin/env bash
# Contrasta cada imagen del corpus EWF con las herramientas de libewf como oráculo independiente:
# ewfverify (sumas de cada trozo y hashes almacenados) y ewfexport (conversión a RAW, cuyo SHA-256
# debe ser el de la entrada). Guarda la salida de ewfinfo para el manifiesto.
#
# Uso: bash tests/generators/ewf/check_oracle.sh <directorio_del_corpus>
set -euo pipefail

OUT=${1:?uso: check_oracle.sh <directorio_del_corpus>}
OUT=$(cd "$OUT" && pwd)
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

while read -r name input _rest; do
  first="$OUT/images/$name/$name.E01"
  echo "== $name"
  ewfinfo "$first" > "$OUT/oracle/$name.info.txt" 2>&1 || { cat "$OUT/oracle/$name.info.txt"; exit 1; }
  ewfverify -q "$first" > "$OUT/oracle/$name.verify.txt" 2>&1 || {
    cat "$OUT/oracle/$name.verify.txt"; echo "ewfverify falló en $name" >&2; exit 1; }
  rm -rf "$WORK"/*
  ewfexport -u -q -f raw -t "$WORK/export" "$first" > "$OUT/oracle/$name.export.txt" 2>&1 || {
    cat "$OUT/oracle/$name.export.txt"; echo "ewfexport falló en $name" >&2; exit 1; }
  ls -l "$WORK"
  # ewfexport escribe el RAW (dividido o no) y, aparte, un fichero .info con los metadatos.
  exported=$(ls "$WORK"/export* | grep -v '\.info$' | sort)
  got=$(cat $exported | sha256sum | cut -d' ' -f1)
  want=$(sha256sum "$OUT/inputs/$input.raw" | cut -d' ' -f1)
  echo "$name ewfexport=$got entrada=$want"
  [ "$got" = "$want" ] || { echo "ewfexport de $name no coincide con la entrada" >&2; exit 1; }
done < "$OUT/cases.txt"
echo "ewfverify y ewfexport coinciden con las entradas en $(wc -l < "$OUT/cases.txt") casos"
