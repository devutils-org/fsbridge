#!/usr/bin/env bash
# FSBridge benchmark harness. Raw results: benchmarks/results/<stamp>/raw.jsonl
#
# Fairness rules (see benchmarks/README.md):
#  * every command is timed *including* `sync -f <dest>`: tools that do not
#    fsync are not advantaged over tools that do;
#  * the source page cache is evicted before each run (posix_fadvise
#    DONTNEED via `fsbridge-lab evict`, no root, no global side effect);
#  * cp runs with --reflink=never: on btrfs/xfs cp clones extents by default
#    (coreutils >= 9), which is not a data copy. The reflink time is
#    reported separately, labelled as such;
#  * rsync is not installed on the host: it runs in a long-lived Alpine
#    container on the same bind-mounted directory, timed *inside* the
#    container (container start-up excluded);
#  * N repetitions, the median is reported, every raw sample is kept.
#
# usage: benchmarks/run.sh [reps] [large_count] [large_mib] [small_count]
set -euo pipefail
cd "$(dirname "$0")/.."
REPS=${1:-3}; LARGE=${2:-4}; LMIB=${3:-1024}; SMALL=${4:-20000}
STAMP=$(date -u +%Y%m%dT%H%M%SZ)
OUT=benchmarks/results/$STAMP; mkdir -p "$OUT"
WORK=$(pwd)/benchmarks/work; mkdir -p "$WORK"
cargo build -q --release -p fsbridge-cli -p fsbridge-testkit
cargo build -q --release -p fsbridge-testkit --target x86_64-unknown-linux-musl
FSB=$(pwd)/target/release/fsbridge
LAB=$(pwd)/target/release/fsbridge-lab
LABS=$(pwd)/target/x86_64-unknown-linux-musl/release/fsbridge-lab
export FSBRIDGE_STATE_DIR=$WORK/state

{
  echo "date: $STAMP"; echo "git: $(git rev-parse --short HEAD) $(git status --porcelain | wc -l) uncommitted"
  echo "kernel: $(uname -sr)"; echo "cpu: $(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2) x$(nproc)"
  echo "mem: $(grep MemTotal /proc/meminfo | awk '{print $2/1048576 " GiB"}')"
  echo "work fs: $(df -T "$WORK" | awk 'NR==2{print $2, $1}')"
  echo "disk: $(lsblk -dno MODEL "/dev/$(lsblk -no PKNAME "$(df "$WORK" | awk 'NR==2{print $1}')" | head -1)" 2>/dev/null)"
  echo "cp: $(cp --version | head -1)"; echo "fsbridge: $($FSB --version)"
  echo "e2fsprogs: $(debugfs -V 2>&1 | head -1)"
  echo "params: reps=$REPS large=${LARGE}x${LMIB}MiB small=${SMALL}x4KiB"
} > "$OUT/env.txt"

# Data sets (seeded, regenerated only when parameters change).
KEY="l${LARGE}x${LMIB}-s${SMALL}"
if [ ! -f "$WORK/data-$KEY.ok" ]; then
  rm -rf "$WORK"/data-* "$WORK"/img-*
  $LAB bench-data "$WORK/data-$KEY/large" --large "$LARGE" --large-mib "$LMIB" --small 0
  $LAB bench-data "$WORK/data-$KEY/small" --large 0 --small "$SMALL"
  # ext4 image holding both sets, for the image -> host scenario.
  total=$(du -sm "$WORK/data-$KEY" | cut -f1)
  mke2fs -q -t ext4 -d "$WORK/data-$KEY" "$WORK/img-$KEY.img" "$((total * 12 / 10 + 256))M"
  sync; touch "$WORK/data-$KEY.ok"
fi
SRC=$WORK/data-$KEY; IMG=$WORK/img-$KEY.img; DST=$WORK/dst
echo "rsync version: $(docker run --rm alpine:latest sh -c 'apk add -q rsync >/dev/null && rsync --version | head -1')" >> "$OUT/env.txt"

CT=fsbridge-bench-$$
docker run -d --rm --name "$CT" -v "$WORK":/w -v "$LABS":/lab:ro alpine:latest sleep infinity >/dev/null
trap 'docker rm -f "$CT" >/dev/null 2>&1 || true' EXIT
docker exec "$CT" apk add -q rsync >/dev/null

run() { # scenario tool rep cmd...
  local scen=$1 tool=$2 rep=$3; shift 3
  rm -rf "$DST" "$FSBRIDGE_STATE_DIR"; sync
  $LAB evict "$SRC" 2>/dev/null; $LAB evict "$IMG" 2>/dev/null
  local m
  m=$("$@")
  echo "{\"scenario\":\"$scen\",\"tool\":\"$tool\",\"rep\":$rep,\"m\":$m}" | tee -a "$OUT/raw.jsonl"
}
host() { $LAB measure -- sh -c "$1 && sync -f $DST"; }
ctr()  { docker exec "$CT" /lab measure -- sh -c "$1 && sync -f /w/dst"; }

for rep in $(seq 1 "$REPS"); do
  for set in large small; do
    S=$SRC/$set
    run "$set" "cp -a --reflink=never" "$rep" host "cp -a --reflink=never $S $DST"
    run "$set" "rsync -a --whole-file (container)" "$rep" ctr "rsync -a --whole-file /w/data-$KEY/$set/ /w/dst/"
    run "$set" "fsbridge --verify fast" "$rep" host "$FSB copy -q --verify fast $S $DST"
    run "$set" "fsbridge --verify verified" "$rep" host "$FSB copy -q $S $DST"
    run "$set" "fsbridge --verify verified -j16" "$rep" host "$FSB copy -q -j 16 $S $DST"
    run "$set" "fsbridge --verify fast --no-journal" "$rep" host "$FSB copy -q --verify fast --no-journal $S $DST"
    if [ "$(df -T "$WORK" | awk 'NR==2{print $2}')" = btrfs ]; then
      run "$set" "cp -a --reflink=always (clone, NOT a data copy)" "$rep" host "cp -a --reflink=always $S $DST"
    fi
  done
  # ext4 image -> host directory (no kernel mount involved)
  run image "debugfs rdump" "$rep" host "mkdir -p $DST && debugfs -R 'rdump / $DST' $IMG 2>/dev/null"
  run image "fsbridge --verify fast" "$rep" host "$FSB copy -q --verify fast $IMG:/ $DST"
  run image "fsbridge --verify verified" "$rep" host "$FSB copy -q $IMG:/ $DST"
done
rm -rf "$DST"
python3 benchmarks/summarize.py "$OUT" "$SRC" | tee "$OUT/summary.md"
