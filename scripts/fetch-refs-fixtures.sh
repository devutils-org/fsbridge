#!/usr/bin/env bash
# Download the Windows-written ReFS test images of the forefst project
# (Creative Commons Attribution 4.0, DOI 10.5281/zenodo.24747110, pack
# "refs-secondary-pre314": ReFS 3.4 / 3.7 / 3.9 / 3.10 and a 3.4 -> 3.14
# upgrade, 4 KiB and 64 KiB clusters) into fixtures/generated/refs/,
# checking the pinned SHA-256 of the archive and of every image.
#
# The archive is 2.9 GB; the extracted images are sparse (about 3 GB on disk,
# up to 2 TB apparent): extract only with GNU tar onto a file system with
# sparse files. Nothing is executed from the archive.
#
# usage: scripts/fetch-refs-fixtures.sh   (prints the image directory)
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT="$ROOT/fixtures/generated/refs"
URL=https://zenodo.org/records/24747110/files/refs-secondary-pre314.tar.zst?download=1
SUM=3b3eb892a30a1ae9ad6960c2f69b724420d3e6ba72fe623a5769e75d5a4ede0e
DIR="$OUT/refs-secondary-pre314"
mkdir -p "$OUT"
if [ ! -f "$DIR/.verified" ]; then
  if ! echo "$SUM  $OUT/pack.tar.zst" | sha256sum -c --quiet - 2>/dev/null; then
    curl -sSfL -C - -o "$OUT/pack.tar.zst.part" "$URL"
    echo "$SUM  $OUT/pack.tar.zst.part" | sha256sum -c --quiet -
    mv "$OUT/pack.tar.zst.part" "$OUT/pack.tar.zst"
  fi
  rm -rf "$DIR"
  zstd -dc "$OUT/pack.tar.zst" | tar -C "$OUT" -xSf - --no-same-owner
  (cd "$DIR" && sha256sum -c --quiet SHA256SUMS)
  touch "$DIR/.verified"
fi
echo "$DIR"
