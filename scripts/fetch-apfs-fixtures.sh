#!/usr/bin/env bash
# Download the macOS-written APFS test images of the dfvfs project
# (Apache-2.0, https://github.com/log2timeline/dfvfs/tree/main/test_data)
# into fixtures/generated/apfs/, checking pinned SHA-256 digests.
#
# With --oracle, also runs scripts/apfs-oracle.sh to record what libfsapfs
# (an independent implementation) sees in each image.
#
# usage: scripts/fetch-apfs-fixtures.sh [--oracle]
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT="$ROOT/fixtures/generated/apfs"
BASE=https://raw.githubusercontent.com/log2timeline/dfvfs/main/test_data
mkdir -p "$OUT"
fetch() {
  local name=$1 sum=$2
  if [ -f "$OUT/$name" ] && echo "$sum  $OUT/$name" | sha256sum -c --quiet - 2>/dev/null; then
    return
  fi
  curl -sSfL -o "$OUT/$name.part" "$BASE/$name"
  echo "$sum  $OUT/$name.part" | sha256sum -c --quiet -
  mv "$OUT/$name.part" "$OUT/$name"
  echo "fetched $name"
}
fetch apfs.raw e3e3adcbbf189403d892b013d6cba155f2e58e42ff5eb541ec681c37a91a3f29
fetch apfs_encrypted.dmg 33fe6f183aeb1a95fec68efdab17d59aedbad3d8ef1a117d411117376d9d8485
if [ "${1:-}" = "--oracle" ]; then
  "$ROOT/scripts/apfs-oracle.sh" "$OUT/apfs.raw" > "$OUT/apfs.raw.oracle.json.part"
  mv "$OUT/apfs.raw.oracle.json.part" "$OUT/apfs.raw.oracle.json"
  echo "wrote $OUT/apfs.raw.oracle.json"
fi
