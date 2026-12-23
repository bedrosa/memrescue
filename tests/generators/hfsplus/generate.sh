#!/usr/bin/env bash
# Genera el corpus HFS+/HFSX en un ejecutor Linux desechable (workflow hfsplus-corpus.yml, #93).
#
# Uso: bash tests/generators/hfsplus/generate.sh <directorio_salida>
#
# Necesita: mkfs.hfsplus (hfsprogs), el módulo hfsplus del núcleo, sudo (montaje por bucle) y
# python3. Solo se usa en un ejecutor de GitHub Actions: monta las imágenes recién creadas en un
# directorio temporal y nunca toca otro dispositivo.
#
# Contenido determinista (populate.py); las fechas dependen de la hora del ejecutor y no forman
# parte de la verdad del corpus.
#
# Salida: <dir>/images/*.img, <dir>/intent/*.intent.tsv (ruta, SHA-256 del fork de datos, estado
# previsto y SHA-256 del fork de recursos o «-») y <dir>/SHA256SUMS.
set -euo pipefail

OUT=${1:?uso: generate.sh <directorio_salida>}
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
export PATH="$PATH:/usr/sbin:/sbin" LC_ALL=C.UTF-8 TZ=UTC
mkdir -p "$OUT/images" "$OUT/intent"
OUT=$(cd "$OUT" && pwd)
MNT=$(mktemp -d)
trap 'sudo umount "$MNT" 2>/dev/null || true; rmdir "$MNT" 2>/dev/null || true' EXIT

# make NOMBRE MIB OPCIONES_MKFS...
make() {
  local name=$1 mib=$2
  shift 2
  local img="$OUT/images/$name.img"
  rm -f "$img"
  truncate -s "${mib}M" "$img"
  mkfs.hfsplus -v MemRescue "$@" "$img" >/dev/null
  sudo mount -t hfsplus -o loop "$img" "$MNT"
  sudo python3 -I "$HERE/populate.py" "$MNT" "$OUT/intent/$name.intent.tsv"
  sync
  sudo umount "$MNT"
  sudo chown "$(id -u):$(id -g)" "$img" "$OUT/intent/$name.intent.tsv"
}

make hfsplus_4k 64
make hfsplus_b512 48 -b 512
make hfsx_cs 64 -s
make hfsplus_8k 96 -b 8192

(cd "$OUT/images" && sha256sum -- *.img) > "$OUT/SHA256SUMS"
cat "$OUT/SHA256SUMS"
