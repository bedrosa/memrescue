#!/usr/bin/env bash
# Genera el corpus Ext2/3/4 en un ejecutor Linux desechable (workflow ext-corpus.yml, #92).
#
# Uso: bash tests/generators/ext/generate.sh <directorio_salida>
#
# Necesita: mke2fs, e2fsck y debugfs (e2fsprogs) y python3. No monta nada ni usa dispositivos loop
# ni privilegios: mke2fs -d llena la imagen desde un árbol de ficheros, e2fsck -fD indexa los
# directorios grandes (htree) y debugfs -w borra y escribe dentro del fichero de imagen.
#
# Los borrados los hace `debugfs rm`/`rmdir`: el inodo queda con dtime y sin enlaces y sus bloques
# se liberan en el mapa de bits, pero el mapa del inodo (extents o punteros) se conserva. Es el
# caso de ext2 con el núcleo; el ext4 del núcleo borra el árbol de extents y ese caso lo cubren las
# pruebas sintéticas del crate.
#
# Reproducibilidad: UUID y semilla de hash fijos; el contenido de los ficheros es determinista
# (ext_content.py) y las operaciones siguen un orden fijo. Las fechas dependen de la hora del
# ejecutor: no forman parte de la verdad del corpus.
#
# Salida: <dir>/images/*.img, <dir>/intent/*.intent.tsv (ruta, SHA-256 original y estado previsto:
# live, deleted o deleted_clean) y <dir>/SHA256SUMS.
set -euo pipefail

OUT=${1:?uso: generate.sh <directorio_salida>}
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
export PATH="$PATH:/usr/sbin:/sbin"
export LC_ALL=C.UTF-8 TZ=UTC
mkdir -p "$OUT/images" "$OUT/intent"
OUT=$(cd "$OUT" && pwd)
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
INTENT=""
TREE=""

# put SEMILLA TAMAÑO RUTA [HUECOS]: crea el fichero en el árbol y anota su SHA-256 en el intent.
put() {
  local seed=$1 size=$2 dest=$3 holes=${4:-}
  local sha
  mkdir -p "$(dirname "$TREE$dest")"
  sha=$(python3 -I "$HERE/ext_content.py" "$seed" "$size" "$TREE$dest" "$holes")
  printf '%s\t%s\t%s\n' "$dest" "$sha" "live" >> "$INTENT"
}

# later SEMILLA TAMAÑO RUTA: fichero que se escribe después con debugfs (no está en el árbol).
later() {
  local seed=$1 size=$2 dest=$3
  local sha
  sha=$(python3 -I "$HERE/ext_content.py" "$seed" "$size" "$WORK/later_$seed")
  printf '%s\t%s\t%s\n' "$dest" "$sha" "live" >> "$INTENT"
}

# mark RUTA ESTADO: cambia el estado previsto de una ruta del intent.
mark() {
  python3 -I "$HERE/ext_content.py" --mark "$INTENT" "$1" "$2"
}

# dbg IMG: ejecuta con debugfs -w las órdenes de la entrada estándar y falla si alguna da error.
dbg() {
  local img=$1 log
  cat > "$WORK/cmds"
  log=$(debugfs -w -f "$WORK/cmds" "$img" 2>&1)
  if grep -E -i "error|not found|cannot|could not|invalid" <<< "$log" | grep -v "^debugfs"; then
    echo "$log"
    echo "debugfs falló en $img" >&2
    exit 1
  fi
}

populate() {
  local bs=$1
  put 1 120 "/readme.txt"
  put 2 $((bs * 5 + 17)) "/Informe anual 2024.pdf"
  put 3 $((bs * 2 + 3)) "/ñandú año.bin"
  put 4 0 "/vacio.dat"
  put 5 $((bs + 9)) "/docs/carta.txt"
  put 6 333 "/docs/sub/deep/hondo.txt"
  # Punteros indirectos simple, doble (ext2/3) o varios extents (ext4).
  put 7 $((bs * 12 + bs * (bs / 4) + bs * 3 + 1)) "/grande/indirecto doble.bin"
  put 8 $((bs * 40)) "/grande/disperso.bin" "$((bs * 3)):$((bs * 5)),$((bs * 20)):$((bs * 12))"
  # Directorio grande: e2fsck -fD lo convierte en htree si el volumen tiene dir_index.
  for i in $(seq 1 300); do
    put $((1000 + i)) 40 "/muchos/fichero con nombre largo número $i.txt"
  done
  mkdir -p "$TREE/vacía"
  ln -s "readme.txt" "$TREE/enlace corto"
  ln -s "docs/sub/deep/$(printf 'x%.0s' $(seq 1 80))/../hondo.txt" "$TREE/enlace largo"
}

# operate IMG BS: operaciones con debugfs después del formateo.
operate() {
  local img=$1 bs=$2 i
  # Fragmentación: 40 ficheros de 2 bloques, se borran los pares y un fichero nuevo ocupa los
  # huecos (muchos extents en ext4: árbol de profundidad 1).
  {
    echo "mkdir /frag"
    echo "cd /frag"
    for i in $(seq 1 40); do
      python3 -I "$HERE/ext_content.py" $((2000 + i)) $((bs * 2)) "$WORK/relleno_$i" > /dev/null
      echo "write $WORK/relleno_$i relleno_$i"
    done
  } | dbg "$img"
  {
    for i in $(seq 2 2 40); do echo "rm /frag/relleno_$i"; done
  } | dbg "$img"
  for i in $(seq 1 40); do
    if [ $((i % 2)) -eq 0 ]; then
      printf '%s\t%s\t%s\n' "/frag/relleno_$i" "-" "deleted" >> "$INTENT"
    else
      printf '%s\t%s\t%s\n' "/frag/relleno_$i" \
        "$(sha256sum "$WORK/relleno_$i" | cut -d' ' -f1)" "live" >> "$INTENT"
    fi
  done
  later 9 $((bs * 30 + 7)) "/frag/fragmentado.bin"
  printf 'cd /frag\nwrite %s fragmentado.bin\n' "$WORK/later_9" | dbg "$img"
  # Borrados limpios al final: sus bloques quedan libres y nadie los vuelve a usar.
  {
    echo "rm /docs/carta.txt"
    echo "rm \"/Informe anual 2024.pdf\""
    echo "rm /docs/sub/deep/hondo.txt"
    echo "rmdir /docs/sub/deep"
    echo "rm \"/muchos/fichero con nombre largo número 7.txt\""
    echo "rm \"/muchos/fichero con nombre largo número 150.txt\""
  } | dbg "$img"
  mark /docs/carta.txt deleted_clean
  mark "/Informe anual 2024.pdf" deleted_clean
  mark /docs/sub/deep/hondo.txt deleted_clean
  mark "/muchos/fichero con nombre largo número 7.txt" deleted_clean
  mark "/muchos/fichero con nombre largo número 150.txt" deleted_clean
}

# make NOMBRE TIPO BLOQUE MIB [OPCIONES DE mke2fs...]
make() {
  local name=$1 type=$2 bs=$3 mib=$4
  shift 4
  local img="$OUT/images/$name.img"
  INTENT="$OUT/intent/$name.intent.tsv"
  TREE="$WORK/tree_$name"
  rm -rf "$img" "$INTENT" "$TREE"
  mkdir -p "$TREE"
  : > "$INTENT"
  populate "$bs"
  mke2fs -F -q -t "$type" -b "$bs" -L MEMRESCUE -U 4d522d45-5854-4000-8000-000000000092 \
    -E root_owner=0:0,hash_seed=4d522d45-5854-4000-8000-000000000093 "$@" \
    -d "$TREE" "$img" "${mib}M"
  # Indexa los directorios grandes (código 1: se optimizaron directorios).
  local code=0
  e2fsck -fyD "$img" > /dev/null 2>&1 || code=$?
  if [ "$code" -gt 1 ]; then echo "e2fsck -fyD $name: código $code" >&2; exit 1; fi
  operate "$img" "$bs"
  code=0
  e2fsck -fn "$img" > "$WORK/fsck.log" 2>&1 || code=$?
  if [ "$code" -ne 0 ]; then cat "$WORK/fsck.log"; echo "e2fsck -fn $name: código $code" >&2; exit 1; fi
}

make ext2_1k ext2 1024 16 -I 128
make ext3_4k ext3 4096 32
make ext4_4k ext4 4096 64
make ext4_1k_gdtcsum ext4 1024 32 -O ^metadata_csum,^64bit,uninit_bg
make ext4_2k_noflex ext4 2048 32 -O ^flex_bg,^huge_file -I 256

(cd "$OUT/images" && sha256sum -- *.img) > "$OUT/SHA256SUMS"
cat "$OUT/SHA256SUMS"
