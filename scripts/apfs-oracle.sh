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
# The oracle version is pinned and recorded in the JSON ("libfsapfs_version").
LIBFSAPFS_VERSION=20261030
docker run --rm --network=bridge \
  -v "$IMG":/img:ro -v "$HERE/apfs-oracle.py":/oracle.py:ro alpine:latest sh -euc '
log=/tmp/install.log
# Pinned version, no fallback: the install log is shown if it fails.
if ! { apk add -q python3 py3-pip build-base python3-dev zlib-dev &&
       pip install --break-system-packages -q --root-user-action=ignore \
         "libfsapfs-python==$1"; } >$log 2>&1; then
  cat $log >&2
  echo "apfs-oracle: cannot install libfsapfs-python==$1" >&2
  exit 1
fi
python3 -I /oracle.py /img "$0" "$1"
' "$OFF" "$LIBFSAPFS_VERSION"
