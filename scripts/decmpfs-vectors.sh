#!/usr/bin/env bash
# Compress the files of <in-dir> with independent compressors (Python's
# zlib, Apple's reference LZVN and LZFSE encoders built from
# https://github.com/lzfse/lzfse at a pinned commit) into <out-dir>, inside a
# throw-away, unprivileged Alpine container (network only to fetch the
# packages and the lzfse sources). See decmpfs-vectors.py for the layout.
#
# With a third argument "decode", <in-dir> instead holds `<name>.<algo>`
# streams with `<name>.size` files, and the reference decoders write
# `<name>.<algo>.out` (and `<name>.<algo>.status`) into <out-dir>
# (differential testing of FSBridge's decoders).
#
# usage: scripts/decmpfs-vectors.sh <in-dir> <out-dir> [decode]
set -euo pipefail
IN=$(realpath "${1:?in dir}")
OUT=$(realpath -m "${2:?out dir}")
MODE=${3:-encode}
HERE=$(cd "$(dirname "$0")" && pwd)
LZFSE_COMMIT=e634ca58b4821d9f3d560cdc6df5dec02ffc93fd
mkdir -p "$OUT"
docker run --rm -e HUID="$(id -u)" -e HGID="$(id -g)" \
  -v "$IN":/in:ro -v "$OUT":/out -v "$HERE":/s:ro alpine:latest sh -euc '
log=/tmp/build.log
if ! { apk add -q build-base git python3 &&
       git clone -q https://github.com/lzfse/lzfse /tmp/lzfse &&
       git -C /tmp/lzfse checkout -q "$0" &&
       cc -O2 -I/tmp/lzfse/src -o /tmp/codec /s/decmpfs-codec.c \
         $(ls /tmp/lzfse/src/*.c | grep -v lzfse_main.c); } >$log 2>&1; then
  cat $log >&2; echo "decmpfs-vectors: build failed" >&2; exit 1
fi
if [ "$1" = decode ]; then
  for f in /in/*.lzvn /in/*.lzfse; do
    [ -f "$f" ] || continue
    b=$(basename "$f"); name=${b%.*}; algo=${b##*.}
    st=0; /tmp/codec "$algo-decode" "$f" "/out/$b.out" "$(cat "/in/$name.size")" || st=$?
    echo $st > "/out/$b.status"
  done
else
  python3 -I /s/decmpfs-vectors.py /in /out /tmp/codec "$0"
fi
chown -R "$HUID:$HGID" /out
' "$LZFSE_COMMIT" "$MODE"
