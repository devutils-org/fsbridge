#!/usr/bin/env bash
# Memory benchmark of the transfer planner / executor on large trees.
# Raw results: benchmarks/results/<stamp>-memory/raw.jsonl
#
# For each tree size N (default 200000 and 1000000 one-KiB files spread over
# 100 directories) and each fsbridge binary given (label=path, default: the
# freshly built one), measures peak RSS and wall/user/sys time of
#   * fsbridge copy <host dir> <dst>              (host -> host)
#   * fsbridge copy <ext4 image>:/ <dst>          (image built with mke2fs -d)
#   * fsbridge copy --dry-run <host dir> <missing> (planning only)
# with `fsbridge-lab measure` (getrusage of the child). Nothing is mounted;
# data, images and destinations live under benchmarks/work/ and are deleted
# at the end unless KEEP=1.
#
# usage: benchmarks/mem.sh [sizes] [label=binary ...]
#   e.g. benchmarks/mem.sh "200000 1000000" base=/tmp/fsbridge-old new=target/release/fsbridge
set -euo pipefail
cd "$(dirname "$0")/.."
SIZES=${1:-"200000 1000000"}; shift || true
cargo build -q --release -p fsbridge-cli -p fsbridge-testkit
LAB=$(pwd)/target/release/fsbridge-lab
BINS=("$@"); [ ${#BINS[@]} -eq 0 ] && BINS=("new=$(pwd)/target/release/fsbridge")
STAMP=$(date -u +%Y%m%dT%H%M%SZ)
OUT=benchmarks/results/$STAMP-memory; mkdir -p "$OUT"
WORK=$(pwd)/benchmarks/work/mem; mkdir -p "$WORK"
{
  echo "date: $STAMP"; echo "git: $(git rev-parse --short HEAD) $(git status --porcelain | wc -l) uncommitted"
  echo "kernel: $(uname -sr)"; echo "cpu: $(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2) x$(nproc)"
  echo "mem: $(grep MemTotal /proc/meminfo | awk '{print $2/1048576 " GiB"}')"
  echo "work fs: $(df -T "$WORK" | awk 'NR==2{print $2, $1}')"
  echo "sizes: $SIZES"; for b in "${BINS[@]}"; do echo "binary: $b"; done
} > "$OUT/env.txt"

measure() { # label scenario n args...
  local label=$1 scen=$2 n=$3; shift 3
  rm -rf "$WORK/dst" "$WORK/state"; sync
  local m
  m=$(FSBRIDGE_STATE_DIR=$WORK/state $LAB measure -- "$@" 2>/dev/null)
  local made; made=$( [ -d "$WORK/dst" ] && find "$WORK/dst" | wc -l || echo 0)
  rm -rf "$WORK/dst" "$WORK/state"
  echo "{\"label\":\"$label\",\"scenario\":\"$scen\",\"entries\":$n,\"dst_entries\":$made,\"m\":$m}" | tee -a "$OUT/raw.jsonl"
}

for n in $SIZES; do
  src=$WORK/s$n; img=$WORK/s$n.img
  if [ ! -f "$WORK/s$n.ok" ]; then
    rm -rf "$src" "$img"
    $LAB bench-data "$src" --large 0 --small "$n" --small-kib 1
    mke2fs -q -t ext4 -N $((n + n / 10 + 1000)) -d "$src" "$img" "$((n * 6 / 1000 + 256))M"
    touch "$WORK/s$n.ok"
  fi
  for b in "${BINS[@]}"; do
    label=${b%%=*}; fsb=${b#*=}
    measure "$label" host "$n" "$fsb" copy -q "$src" "$WORK/dst"
    measure "$label" image "$n" "$fsb" copy -q "$img:/" "$WORK/dst"
    measure "$label" plan-only "$n" "$fsb" copy -q --dry-run "$src" "$WORK/dst"
  done
done
python3 - "$OUT/raw.jsonl" > "$OUT/summary.md" <<'EOF'
import json, sys
rows = [json.loads(l) for l in open(sys.argv[1])]
print("| entries | scenario | binary | wall (s) | user+sys (s) | peak RSS (MiB) | RSS / entry (B) |")
print("|---|---|---|---|---|---|---|")
for r in rows:
    m = r["m"]
    print(f"| {r['entries']} | {r['scenario']} | {r['label']} | {m['wall_s']:.1f} | "
          f"{m['user_s'] + m['sys_s']:.1f} | {m['max_rss_kib'] / 1024:.0f} | "
          f"{m['max_rss_kib'] * 1024 / r['entries']:.0f} |")
EOF
cat "$OUT/summary.md"
[ "${KEEP:-0}" = 1 ] || rm -rf "$WORK"
