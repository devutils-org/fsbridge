#!/usr/bin/env bash
# Print the libfsapfs (pyfsapfs) view of volume 0 of an APFS image as JSON.
# Runs in a throw-away, unprivileged Alpine container; the image is mounted
# read-only and nothing is attached or mounted.
#
# usage: scripts/apfs-oracle.sh <image> [<container byte offset>]
set -euo pipefail
IMG=$(realpath "${1:?image}")
OFF=${2:-0}
HERE=$(cd "$(dirname "$0")" && pwd)
docker run --rm --network=bridge \
  -v "$IMG":/img:ro -v "$HERE/apfs-oracle.py":/oracle.py:ro alpine:latest sh -euc '
apk add -q python3 py3-pip build-base python3-dev zlib-dev >/dev/null 2>&1
pip install --break-system-packages -q --root-user-action=ignore libfsapfs-python==20261030 >/dev/null 2>&1 \
  || pip install --break-system-packages -q --root-user-action=ignore libfsapfs-python >/dev/null 2>&1
python3 -c "import pyfsapfs,sys; sys.stderr.write(\"libfsapfs \"+pyfsapfs.get_version()+\"\\n\")"
python3 -I /oracle.py /img "$0"
' "$OFF"
