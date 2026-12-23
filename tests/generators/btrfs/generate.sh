#!/usr/bin/env bash
# Genera el corpus Btrfs en un ejecutor Linux desechable (workflow btrfs-corpus.yml, #95).
#
# Uso: bash tests/generators/btrfs/generate.sh <directorio_salida>
#
# Necesita: btrfs-progs, python3, sudo y dispositivos loop (los ejecutores de GitHub los tienen).
# mkfs.btrfs crea el volumen en un fichero; el controlador de Linux lo monta por loop para
# poblarlo (compresión zlib por opción de montaje, subvolúmenes, instantáneas, nodatacow,
# huecos, reservas, enlaces) y la verdad del corpus se toma del propio controlador montado en
# solo lectura (build_manifests.py). Nunca se ejecuta en el equipo del desarrollador.
#
# Salida: <dir>/images/*.img, <dir>/manifests/<imagen>.{tsv,subvols.tsv,intent.tsv} y
# <dir>/SHA256SUMS.
set -euo pipefail

OUT=${1:?uso: generate.sh <directorio_salida>}
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
export LC_ALL=C.UTF-8 TZ=UTC
mkdir -p "$OUT/images" "$OUT/manifests"
OUT=$(cd "$OUT" && pwd)
MNT=$(mktemp -d)
trap 'sudo umount "$MNT" 2>/dev/null || true; rmdir "$MNT" 2>/dev/null || true' EXIT

# make NOMBRE "OPCIONES_MKFS" "OPCIONES_MONTAJE"
make() {
  local name=$1 mkfs_opts=$2 mount_opts=$3
  local img="$OUT/images/$name.img"
  rm -f "$img"
  truncate -s 1G "$img"
  # shellcheck disable=SC2086
  mkfs.btrfs -q -f -L MEMRESCUE $mkfs_opts "$img"
  sudo mount -o "loop,$mount_opts" "$img" "$MNT"
  sudo python3 -I "$HERE/populate.py" "$MNT" "$OUT/manifests/$name.intent.tsv"
  sudo btrfs filesystem sync "$MNT"
  sudo umount "$MNT"
  sudo mount -o loop,ro,subvolid=5 "$img" "$MNT"
  sudo python3 -I "$HERE/build_manifests.py" "$MNT" "$OUT/manifests/$name"
  sudo umount "$MNT"
  sudo chown "$(id -u):$(id -g)" "$OUT/manifests/$name".*
  btrfs inspect-internal dump-super "$img" | grep -E '^(generation|csum_type|nodesize|incompat_flags)' || true
}

make default_zlib "" "compress=zlib"
make node4k_single "-n 4096 -m single -d single" "compress=zlib"
make xxhash_dup "--csum xxhash -m dup -d dup" "defaults"
make sha256_holes "--csum sha256 -O ^no-holes" "compress=zlib"

(cd "$OUT/images" && sha256sum -- *.img) > "$OUT/SHA256SUMS"
cat "$OUT/SHA256SUMS"
