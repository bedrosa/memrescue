#!/usr/bin/env bash
# Genera el corpus ISO9660 en un ejecutor Linux desechable (workflow iso-corpus.yml, #94).
#
# Uso: bash tests/generators/iso/generate.sh <directorio_salida>
#
# Necesita: xorriso, genisoimage y python3. No monta nada ni usa dispositivos: las herramientas
# escriben ficheros de imagen.
#
# Salida: <dir>/images/*.iso, <dir>/intent/*.intent.tsv (ruta, SHA-256 y tamaño de cada fichero
# regular del árbol de origen) y <dir>/SHA256SUMS.
set -euo pipefail

OUT=${1:?uso: generate.sh <directorio_salida>}
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
export LC_ALL=C.UTF-8 LANG=C.UTF-8 TZ=UTC SOURCE_DATE_EPOCH=1715947200
mkdir -p "$OUT/images" "$OUT/intent"
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

tree() { # tree DIR INTENT [CONJUNTO]
  rm -rf "$1"
  mkdir -p "$1"
  python3 -I "$HERE/make_tree.py" "$1" "$2" "${3:-base}"
}

: > "$WORK/base.tsv"
tree "$WORK/base" "$WORK/base.tsv"
: > "$WORK/boot.tsv"
tree "$WORK/boot" "$WORK/boot.tsv" boot

img() { echo "$OUT/images/$1.iso"; }

# Rock Ridge y Joliet con xorriso.
xorriso -no_rc -as mkisofs -R -J -joliet-long -V MEMRESCUE -input-charset utf-8 \
  -o "$(img xorriso_rr_joliet)" "$WORK/base" 2>/dev/null
cp "$WORK/base.tsv" "$OUT/intent/xorriso_rr_joliet.intent.tsv"
# Solo ISO9660 (sin Rock Ridge ni Joliet), nivel 3.
xorriso -no_rc -as mkisofs --norock -iso-level 3 -V MEMRESCUE -input-charset utf-8 \
  -o "$(img xorriso_iso_only)" "$WORK/base" 2>/dev/null
cp "$WORK/base.tsv" "$OUT/intent/xorriso_iso_only.intent.tsv"
# genisoimage con Rock Ridge (reubica los directorios de más de 8 niveles) y Joliet.
genisoimage -quiet -R -J -V MEMRESCUE -input-charset utf-8 \
  -o "$(img genisoimage_rr_joliet)" "$WORK/base"
cp "$WORK/base.tsv" "$OUT/intent/genisoimage_rr_joliet.intent.tsv"
# genisoimage solo con Joliet. Sin Rock Ridge no reubica: omite los directorios de más de 8 niveles
# (ECMA-119 §6.8.2.1) en los dos árboles, y así lo ven también isoinfo y TSK. La intención excluye
# los ficheros con más de 7 directorios por encima.
genisoimage -quiet -J -V MEMRESCUE -input-charset utf-8 \
  -o "$(img genisoimage_joliet)" "$WORK/base"
awk -F '\t' '{ n = split($1, c, "/"); if (n - 2 <= 7) print }' "$WORK/base.tsv" \
  > "$OUT/intent/genisoimage_joliet.intent.tsv"
# El Torito (imagen sin emulación).
xorriso -no_rc -as mkisofs -R -J -V ARRANQUE -input-charset utf-8 \
  -b boot.img -no-emul-boot -boot-load-size 4 -c boot.cat \
  -o "$(img xorriso_eltorito)" "$WORK/boot" 2>/dev/null
cp "$WORK/boot.tsv" "$OUT/intent/xorriso_eltorito.intent.tsv"
# Dos sesiones: la segunda borra /viejo.txt y añade ficheros.
: > "$WORK/s1.tsv"
tree "$WORK/s1" "$WORK/s1.tsv" s1
: > "$WORK/s2.tsv"
tree "$WORK/s2" "$WORK/s2.tsv" s2
MS=$(img xorriso_multisession)
rm -f "$MS"
xorriso -no_rc -outdev "$MS" -volid SESIONES -joliet on -map "$WORK/s1" / -commit 2>/dev/null
xorriso -no_rc -dev "$MS" -rm /viejo.txt -- -map "$WORK/s2" / -commit 2>/dev/null
cp "$WORK/s1.tsv" "$OUT/intent/xorriso_multisession.session1.tsv"
{ grep -v '^/viejo.txt' "$WORK/s1.tsv"; cat "$WORK/s2.tsv"; } > "$OUT/intent/xorriso_multisession.intent.tsv"

(cd "$OUT/images" && sha256sum -- *.iso) > "$OUT/SHA256SUMS"
cat "$OUT/SHA256SUMS"
