#!/usr/bin/env bash
# Genera el corpus FAT12/16/32 en un ejecutor Linux desechable (workflow fat-corpus.yml, #85).
#
# Uso: bash tests/generators/fat/generate.sh <directorio_salida>
#
# Necesita: mkfs.fat (dosfstools), mtools y python3. No monta nada ni usa dispositivos loop:
# mkfs.fat -C crea el fichero de imagen y mtools escribe en él directamente.
#
# Reproducibilidad: mkfs.fat --invariant e -i fijan número de serie y fecha del formateo; el
# contenido de los ficheros es determinista (fat_content.py) y las operaciones siguen un orden fijo.
# Las fechas de los ficheros que crea mtools dependen de la hora del ejecutor: no forman parte de la
# verdad del corpus.
#
# Salida: <dir>/images/*.img, <dir>/intent/*.intent.tsv (ruta, SHA-256 original y estado previsto:
# live, deleted o deleted_clean) y <dir>/SHA256SUMS.
set -euo pipefail

OUT=${1:?uso: generate.sh <directorio_salida>}
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
export PATH="$PATH:/usr/sbin:/sbin"
export MTOOLS_SKIP_CHECK=1 LC_ALL=C.UTF-8 TZ=UTC
mkdir -p "$OUT/images" "$OUT/intent"
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
INTENT=""

# put IMG SEMILLA TAMAÑO RUTA: crea el fichero y anota su SHA-256 en el intent.
put() {
  local img=$1 seed=$2 size=$3 dest=$4
  local sha
  sha=$(python3 -I "$HERE/fat_content.py" "$seed" "$size" "$WORK/f")
  mcopy -i "$img" "$WORK/f" "::$dest"
  printf '%s\t%s\t%s\n' "$dest" "$sha" "live" >> "$INTENT"
}

# mark RUTA ESTADO: cambia el estado previsto de una ruta del intent.
mark() {
  python3 -I "$HERE/fat_content.py" --mark "$INTENT" "$1" "$2"
}

populate() {
  local img=$1 cs=$2
  mmd -i "$img" ::/docs ::/docs/sub ::/docs/sub/deep ::/muchos
  put "$img" 1 120 "/readme.txt"
  put "$img" 2 $((cs * 5 + 17)) "/Informe anual 2024.pdf"
  put "$img" 3 $((cs * 2 + 3)) "/ñandú año.bin"
  put "$img" 4 0 "/vacio.dat"
  put "$img" 5 $((cs + 9)) "/docs/carta.txt"
  put "$img" 6 333 "/docs/sub/deep/hondo.txt"
  put "$img" 16 777 "/docs/MAYUS.TXT"
  for i in $(seq 1 40); do
    put "$img" $((100 + i)) 50 "/muchos/fichero numero $i.txt"
  done
  # Fragmentación: el hueco de B lo ocupa en parte D.
  put "$img" 7 $((cs * 3)) "/frag_a.bin"
  put "$img" 8 $((cs * 2)) "/frag_b.bin"
  put "$img" 9 $((cs * 3)) "/frag_c.bin"
  mdel -i "$img" ::/frag_b.bin
  mark /frag_b.bin deleted
  put "$img" 10 $((cs * 6)) "/fragmentado.bin"
  # Borrado cuyos clústeres puede reutilizar otro fichero.
  put "$img" 14 $((cs * 3)) "/pisado.bin"
  mdel -i "$img" ::/pisado.bin
  mark /pisado.bin deleted
  put "$img" 15 $((cs * 3)) "/nuevo.bin"
  # Borrados limpios (creados y borrados al final: contiguos y libres).
  mmd -i "$img" ::/viejo
  put "$img" 13 $((cs * 2)) "/viejo/foto vieja.jpg"
  put "$img" 11 $((cs * 4 + 5)) "/borrado largo.txt"
  put "$img" 12 100 "/CORTO.BIN"
  mdel -i "$img" "::/borrado largo.txt" ::/CORTO.BIN
  mdeltree -i "$img" ::/viejo
  mark "/borrado largo.txt" deleted_clean
  mark /CORTO.BIN deleted_clean
  mark "/viejo/foto vieja.jpg" deleted_clean
}

# make NOMBRE TIPO SECTOR SECTORES_POR_CLÚSTER KIB
make() {
  local name=$1 fat=$2 sector=$3 spc=$4 kib=$5
  local img="$OUT/images/$name.img"
  INTENT="$OUT/intent/$name.intent.tsv"
  rm -f "$img" "$INTENT"
  : > "$INTENT"
  mkfs.fat -C -F "$fat" -S "$sector" -s "$spc" -i 4d525f46 --invariant -n MEMRESCUE "$img" "$kib" >/dev/null
  populate "$img" $((sector * spc))
}

make fat12_floppy 12 512 1 1440
make fat16_32m 16 512 4 32768
make fat16_4k 16 4096 1 32768
make fat32_64m 32 512 1 65536
make fat32_cl4k 32 512 8 300000

(cd "$OUT/images" && sha256sum -- *.img) > "$OUT/SHA256SUMS"
cat "$OUT/SHA256SUMS"
