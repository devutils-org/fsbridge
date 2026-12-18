#!/usr/bin/env bash
# What independent implementations read from the compressed (decmpfs) files
# of a disposable image, as JSON on stdout:
#
#   apfs    <image>  libfsapfs (pyfsapfs, pinned)
#   hfsplus <image>  libfshfs (pyfshfs, pinned) and hfsfuse (Alpine package,
#                    FUSE mount inside the container)
#
# Runs in a throw-away Alpine container; the image is bind-mounted read-only.
# The HFS+ variant gets /dev/fuse and CAP_SYS_ADMIN for the FUSE mount of
# hfsfuse inside the container (not --privileged); nothing is mounted on
# the host and no kernel module is used.
#
# usage: scripts/decmpfs-oracle.sh <apfs|hfsplus> <image>
set -euo pipefail
KIND=${1:?apfs or hfsplus}
IMG=$(realpath "${2:?image}")
HERE=$(cd "$(dirname "$0")" && pwd)
LIBFSAPFS_VERSION=20261030
LIBFSHFS_VERSION=20260922
case "$KIND" in
apfs)
  docker run --rm -v "$IMG":/img:ro -v "$HERE/decmpfs-oracle.py":/o.py:ro alpine:latest sh -euc '
log=/tmp/install.log
if ! { apk add -q python3 py3-pip build-base python3-dev zlib-dev &&
       pip install --break-system-packages -q --root-user-action=ignore "libfsapfs-python==$0"; } >$log 2>&1; then
  cat $log >&2; echo "decmpfs-oracle: cannot install libfsapfs-python==$0" >&2; exit 1
fi
printf "{\"libfsapfs\": "; python3 -I /o.py libfsapfs /img "$0"; printf "}"
' "$LIBFSAPFS_VERSION"
  ;;
hfsplus)
  docker run --rm --device /dev/fuse --cap-add SYS_ADMIN --security-opt apparmor=unconfined \
    -v "$IMG":/img:ro -v "$HERE/decmpfs-oracle.py":/o.py:ro alpine:latest sh -euc '
log=/tmp/install.log
if ! { apk add -q python3 py3-pip build-base python3-dev zlib-dev hfsfuse fuse &&
       pip install --break-system-packages -q --root-user-action=ignore "libfshfs-python==$0"; } >$log 2>&1; then
  cat $log >&2; echo "decmpfs-oracle: cannot install libfshfs-python==$0 / hfsfuse" >&2; exit 1
fi
printf "{\"libfshfs\": "; python3 -I /o.py libfshfs /img "$0"
mkdir -p /m
hfsfuse /img /m
printf ", \"hfsfuse_version\": \"%s\", \"hfsfuse\": " "$(apk info -e -v hfsfuse 2>/dev/null)"
python3 -I /o.py mounted /m
umount /m
printf "}"
' "$LIBFSHFS_VERSION"
  ;;
*) echo "usage: $0 <apfs|hfsplus> <image>" >&2; exit 2 ;;
esac
