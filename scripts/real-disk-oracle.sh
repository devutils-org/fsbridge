#!/bin/sh
# Kernel-driver manifest of a real partition, for comparison with the
# `fs-manifest` example. The partition is attached through a READ-ONLY loop
# device (`losetup -r`): the block layer refuses every write, whatever the
# driver does. It is then mounted read-only without journal/log replay.
# Runs inside a disposable privileged container; the loop device and mount
# are removed on exit.
#
# Usage (host): scripts/real-disk-oracle.sh /dev/sdXN ext4|btrfs|vfat > theirs.json
set -eu
dev=$1
fs=$2
case $fs in
ext4) opts=ro,noload ;;
btrfs) opts=ro,rescue=nologreplay,subvolid=5 ;;
vfat) opts=ro,tz=UTC,utf8 ;;
*) echo "unsupported fs: $fs" >&2; exit 2 ;;
esac
here=$(cd "$(dirname "$0")" && pwd)
exec docker run --rm --privileged --network=bridge \
  -v "$dev":/src:ro -v "$here/kernel-manifest.py":/km.py:ro alpine:latest sh -euc '
  apk add -q python3 losetup util-linux-misc >/dev/null
  loop=$(losetup -r -f --show /src)
  trap "umount /mnt 2>/dev/null; losetup -d \$loop" EXIT
  [ "$(cat /sys/block/${loop#/dev/}/ro)" = 1 ] || { echo "loop not read-only" >&2; exit 1; }
  mount -t "$2" -o "$3" "$loop" /mnt
  python3 -I /km.py /mnt
' sh "$dev" "$fs" "$opts"
