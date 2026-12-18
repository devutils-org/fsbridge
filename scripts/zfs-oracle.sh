#!/usr/bin/env bash
# Record what OpenZFS' zdb sees in the vdev files of one pool directory:
#   <file>.zdb   zdb -l -u <file>  (labels and uberblock rings of that file)
#   active.txt   zdb -e -p <dir> -u <pool>  (the uberblock spa_load selects)
# The directory is mounted read-only in a throw-away, unprivileged container.
#
# usage: scripts/zfs-oracle.sh <pool-dir> <pool-name>
set -euo pipefail
DIR=$(cd "${1:?pool dir}" && pwd); POOL=${2:?pool name}
OUT=$(mktemp -d); trap 'rm -rf "$OUT"' EXIT
docker run --rm --network=bridge -v "$DIR":/p:ro -v "$OUT":/o alpine:3.23 sh -euc '
apk add -q zfs >/tmp/apk.log 2>&1 || { cat /tmp/apk.log >&2; exit 1; }
for f in /p/*; do
  case "$f" in *.zdb|*.txt|*.log) continue;; esac
  zdb -l -u "$f" > "/o/$(basename "$f").zdb" 2>&1 || true
done
zdb -e -p /p -u "$1" > /o/active.txt 2>&1 || true
chown -R '"$(id -u):$(id -g)"' /o
' _ "$POOL"
cp "$OUT"/* "$DIR"/
