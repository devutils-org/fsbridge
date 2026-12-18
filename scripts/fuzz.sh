#!/usr/bin/env bash
# Mutation fuzzing of every image backend (see crates/fsbridge-cli/examples/mutfuzz.rs).
# usage: scripts/fuzz.sh <image-dir> [iterations] [seeds]
# Images: fsbridge-lab images (ext*) and scripts/make-foreign-fixtures.sh output.
set -euo pipefail
DIR=${1:?image dir}; N=${2:-2000}; SEEDS=${3:-"1 2 3 4"}
cargo build -q --release --example mutfuzz
BIN=target/release/examples/mutfuzz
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
  done
done
exit $fail
