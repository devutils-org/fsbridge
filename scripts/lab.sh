#!/usr/bin/env bash
# Full validation lab. Everything happens on generated data and disposable
# image files under a temporary directory: no host disk is touched.
#
#   scripts/lab.sh            unit + property + ext4 + mount + all Docker oracle labs + short fuzz
#   scripts/lab.sh --quick    skip Docker and fuzz
set -euo pipefail
cd "$(dirname "$0")/.."
QUICK=0; [ "${1:-}" = --quick ] && QUICK=1
step() { printf '\n== %s\n' "$*"; }

step "format / lint"
cargo fmt --all --check
cargo clippy --workspace --all-targets -q -- -D warnings

step "unit, property, ext4 lab, transfer, CLI, mount tests"
cargo test --workspace -q 2>&1 | grep -E "^test result|FAILED|panicked|SKIPPED" || true
cargo test --workspace -q >/dev/null 2>&1 || { echo "test failures"; exit 1; }

if [ $QUICK = 0 ]; then
  if docker info >/dev/null 2>&1; then
    step "FAT / exFAT / NTFS against mtools, Linux exfat, ntfs-3g (Docker)"
    cargo test -q -p fsbridge-cli --test lab_foreign -- --ignored
    step "NTFS LZNT1 / sparse / case-insensitive lookup against ntfs-3g (Docker)"
    cargo test -q --release -p fsbridge-ntfs --test ntfs_features -- --ignored
    step "Btrfs, XFS, HFS+ against btrfs restore, xfs_db, hfsfuse/TSK (Docker)"
    cargo test -q --release -p fsbridge-btrfs --test lab_btrfs -- --ignored
    cargo test -q --release -p fsbridge-xfs --test lab_xfs -- --ignored
    cargo test -q --release -p fsbridge-hfsplus -- --include-ignored --skip fold_matches_reference_table
    step "host --fast-copy on tmpfs/ext4/Btrfs/XFS images vs coreutils (Docker, --privileged loop)"
    cargo test -q -p fsbridge-cli --test lab_fastcopy -- --ignored --nocapture 2>&1 | sed -n '/^kernel/,$p' # pipefail: a failure stops the lab
    step "APFS against libfsapfs (macOS-written dfvfs image, Docker + network)"
    scripts/fetch-apfs-fixtures.sh --oracle >/dev/null
    FSBRIDGE_REQUIRE_FIXTURES=1 cargo test -q --release -p fsbridge-apfs -- --include-ignored
    step "mutation fuzzing (short)"
    T=$(mktemp -d); trap 'rm -rf "$T"' EXIT
    cargo run -q --release -p fsbridge-testkit -- gen "$T/src" --many 50 --big-mib 2 >/dev/null
    cargo run -q --release -p fsbridge-testkit -- gen "$T/fat" --fat-safe --many 30 --big-mib 1 --depth 6 >/dev/null
    cargo run -q --release -p fsbridge-testkit -- images "$T/src" "$T/img" --size-mib 64 >/dev/null
    scripts/make-foreign-fixtures.sh "$T/fat" "$T/img" >/dev/null 2>&1
    rm -f "$T"/img/fat16.img "$T"/img/fat32.img "$T"/img/exfat.img "$T"/img/ntfs.img
    scripts/fuzz.sh "$T/img" 400 "1 2"
  else
    echo "SKIPPED: Docker unavailable (FAT/exFAT/NTFS oracles and fuzz)"
  fi
fi
echo; echo "lab: OK"
