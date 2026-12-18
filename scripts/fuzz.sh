#!/usr/bin/env bash
# Mutation fuzzing of every image backend (see crates/fsbridge-cli/examples/mutfuzz.rs)
# and of the signature probe itself, including the ZFS label / ReFS header
# parsers (crates/fsbridge-probe/examples/probefuzz.rs).
# usage: scripts/fuzz.sh <image-dir> [iterations] [seeds]
# Images: fsbridge-lab images (ext*), scripts/make-foreign-fixtures.sh output,
# ZFS vdev files from scripts/make-zfs-fixtures.sh (detection only: probe fuzz).
set -euo pipefail
DIR=${1:?image dir}; N=${2:-2000}; SEEDS=${3:-"1 2 3 4"}
cargo build -q --release --example mutfuzz
cargo build -q --release -p fsbridge-probe --example probefuzz
BIN=target/release/examples/mutfuzz
PBIN=target/release/examples/probefuzz
fail=0
for img in "$DIR"/*.img; do
  sz=$(stat -c %s "$img"); n=$N
  [ "$sz" -gt $((32<<20)) ] && n=$((N/10))   # large images: fewer copies
  for s in $SEEDS; do
    if out=$(MUTFUZZ_NO_CSUM=1 "$BIN" "$img" "$n" "$s" 2>/dev/null); then
      echo "$(basename "$img") seed=$s: $out"
    else
      echo "$(basename "$img") seed=$s: FAILED (panic escaped or crash)"; fail=1
    fi
    if out=$(PROBEFUZZ_NO_CSUM=1 "$PBIN" "$img" "$n" "$s" 2>/dev/null); then
      echo "$(basename "$img") seed=$s probe: $out"
    else
      echo "$(basename "$img") seed=$s probe: FAILED (panic escaped or crash)"; fail=1
    fi
  done
done
exit $fail
