#!/usr/bin/env bash
# Build disposable ZFS pools with the OpenZFS userspace test tool (ztest:
# libzpool, i.e. the kernel ZFS code built for userspace) in a throw-away
# Alpine container, then record what zdb sees (scripts/zfs-oracle.sh).
# No kernel module, no loop device, no privilege: the vdevs are plain files.
#
# usage: scripts/make-zfs-fixtures.sh <out-dir>
# Writes <out>/<pool>/<pool>.* (vdev files), <out>/<pool>/*.zdb (zdb -l -u),
# <out>/<pool>/active.txt (zdb -e -u: the uberblock the pool import selects),
# <out>/variants.txt and <out>/zfs-version.txt.
set -euo pipefail
OUT=$(mkdir -p "${1:?out dir}" && cd "$1" && pwd)
HERE=$(cd "$(dirname "$0")" && pwd)
# Pinned Alpine release: its zfs package version is recorded in zfs-version.txt.
IMAGE=alpine:3.23
# pool name, ztest options (one data vdev; ztest may add vdevs, spares and
# l2cache devices while it runs: all of them are compared).
VARIANTS="
a9 -a 9 -m 1 -r 1 -R 1 -K raidz
a12 -a 12 -m 1 -r 1 -R 1 -K raidz
a13 -a 13 -m 1 -r 1 -R 1 -K raidz
mirror -a 12 -m 2 -r 1 -R 1 -K raidz
raidz2 -a 12 -m 1 -r 4 -R 2 -K raidz
draid -a 12 -m 1 -r 6 -R 1 -K draid -D 3 -S 1
"
printf '%s\n' "$VARIANTS" | sed '/^$/d' | cut -d' ' -f1 > "$OUT/variants.txt"
docker run --rm --network=bridge -v "$OUT":/out -e "VARIANTS=$VARIANTS" "$IMAGE" sh -euc '
apk add -q zfs >/tmp/apk.log 2>&1 || { cat /tmp/apk.log >&2; exit 1; }
apk list -I 2>/dev/null | grep -E "^zfs-[0-9]" | cut -d" " -f1 > /out/zfs-version.txt
printf "%s\n" "$VARIANTS" | sed "/^\$/d" | while read -r name opts; do
  rm -rf "/out/$name"; mkdir -p "/out/$name"
  # Short run, no kill/restart (-k 0): leaves an imported-then-closed pool.
  if ! ztest -v 1 -s 128m -T 3 -P 3 -k 0 -t 4 -d 2 $opts -p "$name" -f "/out/$name" \
       >"/out/$name/ztest.log" 2>&1; then
    tail -20 "/out/$name/ztest.log" >&2; echo "ztest failed for $name" >&2; exit 1
  fi
  rm -f "/out/$name/zpool.cache"
done
chown -R '"$(id -u):$(id -g)"' /out
'
while read -r name; do
  "$HERE/zfs-oracle.sh" "$OUT/$name" "$name"
done < "$OUT/variants.txt"
