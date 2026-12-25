#!/usr/bin/env bash
# Oráculo md del RAID virtual (issue #82, ADR-031). Crea arrays con Linux md (mdadm) sobre ficheros
# asociados a dispositivos de bucle, escribe a través de /dev/mdX una imagen lógica determinista
# (SHAKE-256 con semilla), registra el SHA-256 que md devuelve al leerla y la configuración que md
# publica en sysfs (nivel, disposición, bloque, orden, data_offset y tamaño usado de cada miembro)
# como raid.toml de MemRescue. No usa código de MemRescue: la verdad la da md.
#
# Uso (en un ejecutor desechable, con sudo): make_md_arrays.sh DIRECTORIO_DE_SALIDA
set -euo pipefail

OUT=${1:?directorio de salida}
MD=/dev/md100
MEMBER_MIB=6
mkdir -p "$OUT"
OUT=$(cd "$OUT" && pwd)

CONTENT="$OUT/content.bin"
python3 -I -c 'import hashlib,sys; sys.stdout.buffer.write(hashlib.shake_256(b"memrescue-raid-md-oracle").digest(64*1024*1024))' > "$CONTENT"

layout_name() {
  # Número de disposición de md (md_p.h / raid5.h) -> nombre de mdadm.
  case "$1:$2" in
    raid4:*) echo "parity-last" ;;
    raid5:0|raid6:0) echo "left-asymmetric" ;;
    raid5:1|raid6:1) echo "right-asymmetric" ;;
    raid5:2|raid6:2) echo "left-symmetric" ;;
    raid5:3|raid6:3) echo "right-symmetric" ;;
    raid5:4|raid6:4) echo "parity-first" ;;
    raid5:5|raid6:5) echo "parity-last" ;;
    *) echo "desconocida-$2" ;;
  esac
}

# mkarray NAME LEVEL N CHUNK_KIB LAYOUT METADATA [TAMAÑOS_MIB...]
mkarray() {
  local name=$1 level=$2 n=$3 chunk=$4 layout=$5 meta=$6
  shift 6
  local dir="$OUT/$name" loops=() i size
  mkdir -p "$dir"
  for ((i = 0; i < n; i++)); do
    size=${1:-$MEMBER_MIB}
    if [ $# -gt 0 ]; then shift; fi
    truncate -s "${size}M" "$dir/m$i.img"
    loops+=("$(sudo losetup --find --show "$dir/m$i.img")")
  done
  local args=(--create "$MD" --run --assume-clean --level="$level" --raid-devices="$n" --metadata="$meta")
  if [ "$chunk" != "-" ]; then args+=(--chunk="$chunk"); fi
  if [ "$layout" != "-" ]; then args+=(--layout="$layout"); fi
  if ! sudo mdadm "${args[@]}" "${loops[@]}" < /dev/null > "$dir/mdadm-create.txt" 2>&1; then
    echo "SKIP $name: mdadm --create falló"; cat "$dir/mdadm-create.txt"
    for l in "${loops[@]}"; do sudo losetup -d "$l"; done
    rm -rf "$dir"
    echo "$name" >> "$OUT/skipped.txt"
    return 0
  fi
  local sys=/sys/block/md100/md
  local bytes; bytes=$(sudo blockdev --getsize64 "$MD")
  head -c "$bytes" "$CONTENT" | sudo dd of="$MD" bs=1M iflag=fullblock oflag=direct status=none
  sudo sync
  echo 3 | sudo tee /proc/sys/vm/drop_caches > /dev/null
  local sha; sha=$(sudo dd if="$MD" bs=1M iflag=direct status=none | sha256sum | cut -d' ' -f1)
  local expected; expected=$(head -c "$bytes" "$CONTENT" | sha256sum | cut -d' ' -f1)
  if [ "$sha" != "$expected" ]; then
    echo "ERROR $name: md no devuelve lo escrito"; exit 1
  fi
  local lvl; lvl=$(cat $sys/level)
  {
    echo "# Array creado por Linux md: $(cat $sys/level), disposición $(cat $sys/layout), bloque $(cat $sys/chunk_size) bytes, metadatos $meta"
    echo 'format = "memrescue-raid"'
    echo 'version = 1'
    case "$lvl" in
      raid0|raid1|raid4|raid5|raid6) echo "level = \"$lvl\"" ;;
      linear) echo 'level = "jbod"' ;;
      *) echo "ERROR nivel $lvl" >&2; exit 1 ;;
    esac
    case "$lvl" in
      raid4|raid5|raid6) echo "layout = \"$(layout_name "$lvl" "$(cat $sys/layout)")\"" ;;
    esac
    case "$lvl" in
      raid0|raid4|raid5|raid6) echo "chunk_bytes = $(cat $sys/chunk_size)" ;;
    esac
    # Miembros en el orden de sus papeles (slot).
    for ((i = 0; i < n; i++)); do
      for d in $sys/dev-*; do
        if [ "$(cat "$d/slot")" = "$i" ]; then
          local dev j file=""; dev=$(basename "$d"); dev=/dev/${dev#dev-}
          for ((j = 0; j < n; j++)); do if [ "${loops[$j]}" = "$dev" ]; then file="m$j.img"; fi; done
          [ -n "$file" ] || { echo "ERROR $name: $dev no es un miembro" >&2; exit 1; }
          echo
          echo '[[member]]'
          echo "path = \"$file\""
          echo "offset_sectors = $(cat "$d/offset")"
          echo "size_sectors = $(( $(cat "$d/size") * 2 ))"
        fi
      done
    done
  } > "$dir/raid.toml"
  {
    echo "size=$bytes"
    echo "sha256=$sha"
    echo "md_level=$lvl"
    echo "md_layout=$(cat $sys/layout)"
    echo "md_chunk=$(cat $sys/chunk_size)"
    echo "metadata=$meta"
  } > "$dir/expect.txt"
  sudo mdadm --detail "$MD" > "$dir/mdadm-detail.txt" 2>&1 || true
  sudo mdadm --stop "$MD" > /dev/null
  for l in "${loops[@]}"; do sudo losetup -d "$l"; done
  echo "OK $name ($lvl, $bytes bytes)"
}

for n in 2 3 5; do mkarray "raid0-n$n-c16" 0 "$n" 16 - 1.2; done
mkarray raid0-n3-c4 0 3 4 - 1.2
mkarray raid1-n2 1 2 - - 1.2
mkarray raid1-n3 1 3 - - 1.2
mkarray raid4-n3-c64 4 3 64 - 1.2
mkarray raid4-n5-c32 4 5 32 - 1.2
for layout in left-asymmetric right-asymmetric left-symmetric right-symmetric parity-first parity-last; do
  for n in 3 4 5; do mkarray "raid5-$layout-n$n-c64" 5 "$n" 64 "$layout" 1.2; done
  for n in 4 5 6; do mkarray "raid6-$layout-n$n-c64" 6 "$n" 64 "$layout" 1.2; done
done
mkarray raid5-left-symmetric-n4-c4 5 4 4 left-symmetric 1.2
mkarray raid5-left-symmetric-n4-c512 5 4 512 left-symmetric 1.2
mkarray raid5-left-symmetric-n4-c64-meta1.0 5 4 64 left-symmetric 1.0
mkarray raid6-left-symmetric-n7-c16 6 7 16 left-symmetric 1.2
mkarray raid6-right-asymmetric-n5-c64-meta1.0 6 5 64 right-asymmetric 1.0
mkarray linear-n3 linear 3 - - 1.2 4 6 5

rm -f "$CONTENT"
echo "Arrays: $(find "$OUT" -name raid.toml | wc -l); omitidos: $(cat "$OUT/skipped.txt" 2>/dev/null | wc -l)"
