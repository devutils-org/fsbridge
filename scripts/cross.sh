#!/usr/bin/env bash
# Cross-compilation matrix + emulated smoke tests (no system change: qemu-user
# and wine run as plain programs inside throw-away Alpine containers).
#
# Status meaning:
#   built   = compiled and linked here
#   compiled-no-link = every crate compiled; final link needs a vendor SDK
#   ran     = executed under an emulator here (NOT the same as native testing)
set -uo pipefail
cd "$(dirname "$0")/.."
IMG=${1:-}   # optional: an ext4 image for the emulated smoke tests
row() { printf '%-28s %s\n' "$1" "$2"; }
for t in x86_64-unknown-linux-gnu x86_64-unknown-linux-musl aarch64-unknown-linux-gnu aarch64-unknown-linux-musl x86_64-pc-windows-gnu; do
  if cargo zigbuild -q --release -p fsbridge-cli --target "$t" >/dev/null 2>&1; then row "$t" built; else row "$t" FAILED; fi
done
for t in x86_64-apple-darwin aarch64-apple-darwin; do
  out=$(cargo zigbuild -q --release -p fsbridge-cli --target "$t" 2>&1)
  if [ $? = 0 ]; then row "$t" built
  elif echo "$out" | grep -q 'unable to find dynamic system library "objc"\|MacOSX.sdk'; then row "$t" "compiled-no-link (needs macOS SDK: set SDKROOT)"
  else row "$t" FAILED; echo "$out" | tail -5; fi
done
cargo check -q --workspace --all-targets --target x86_64-pc-windows-gnu && row "windows (all targets, check)" ok
if [ -n "$IMG" ] && docker info >/dev/null 2>&1; then
  d=$(dirname "$(realpath "$IMG")"); b=$(basename "$IMG")
  docker run --rm -v "$d":/img:ro -v "$PWD/target/aarch64-unknown-linux-musl/release/fsbridge":/fsb:ro alpine sh -c "
    apk add -q qemu-aarch64 >/dev/null; export FSBRIDGE_STATE_DIR=/tmp/s
    qemu-aarch64 /fsb copy -q /img/$b:/ /tmp/o >/dev/null; echo \"aarch64 (qemu-user) copy exit=\$?\"
    qemu-aarch64 /fsb compare /img/$b:/ /tmp/o --no-mode | tail -1"
  docker run --rm -v "$d":/img:ro -v "$PWD/target/x86_64-pc-windows-gnu/release/fsbridge.exe":/fsb.exe:ro alpine sh -c "
    apk add -q wine >/dev/null; export WINEDEBUG=-all WINEPREFIX=/tmp/wp HOME=/tmp
    wine64 /fsb.exe copy -q --on-collision rename 'Z:\\img\\$b:/' 'Z:\\tmp\\o' >/dev/null 2>&1; echo \"windows (wine) copy exit=\$?\"
    wine64 /fsb.exe --version 2>/dev/null; wine64 --version 2>/dev/null"
fi
