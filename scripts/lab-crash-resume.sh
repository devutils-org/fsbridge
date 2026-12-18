#!/usr/bin/env bash
# Crash-resume lab: SIGKILL a real `fsbridge copy` at several points inside a
# throw-away Alpine container, resume it, and check the result with
# independent tools: `rsync --checksum --itemize-changes` (content, modes,
# times, symlinks, hard links, xattrs, fifos) against an uninterrupted copy,
# `rsync` (content, links) and `diff -r` against the source.
#
# Only host temporary directories are used (bind-mounted); nothing is
# mounted or formatted, no privilege is needed.
#
# usage: scripts/lab-crash-resume.sh <src dir> <work dir> <static fsbridge> [verify level] [kill points...]
set -euo pipefail
SRC=$(realpath "$1"); WORK=$(realpath "$2"); BIN=$(realpath "$3"); shift 3
LEVEL=${1:-verified}; shift || true
POINTS=${*:-"3 25 80 160 260 360 450 505"}
docker run --rm -e POINTS="$POINTS" -e LEVEL="$LEVEL" -e HUID="$(id -u)" -e HGID="$(id -g)" \
  -v "$SRC":/src:ro -v "$WORK":/w -v "$BIN":/usr/local/bin/fsbridge:ro \
  alpine:latest sh -euc '
apk add -q --no-progress rsync diffutils attr >/dev/null
trap "chown -R $HUID:$HGID /w" EXIT
export FSBRIDGE_STATE_DIR
fail=0
count() { find "$1" 2>/dev/null | wc -l; }
# rsync itemize: only real differences, the root directory itself excepted
# (its times come from the source root, which differs between the runs).
diffs() { rsync "$@" | grep -v " \./$" || true; }

FSBRIDGE_STATE_DIR=/w/ref-state fsbridge -q copy --verify "$LEVEL" /src /w/reference >/dev/null
total=$(count /w/reference)
echo "reference copy: $total entries"
killed=0
for k in $POINTS; do
  dst=/w/dst-$k; FSBRIDGE_STATE_DIR=/w/state-$k
  fsbridge -q copy --verify "$LEVEL" -j 3 --bwlimit 6M /src "$dst" >/dev/null 2>&1 &
  pid=$!
  at=""
  while kill -0 $pid 2>/dev/null; do
    n=$(count "$dst")
    if [ "$n" -ge "$k" ]; then kill -KILL $pid; at=$n; break; fi
  done
  wait $pid 2>/dev/null || true
  if [ -z "$at" ]; then echo "kill point $k: copy finished first"; continue; fi
  killed=$((killed + 1))
  id=$(ls "$FSBRIDGE_STATE_DIR/transfers")
  set +e
  out=$(fsbridge resume "$id" 2>&1); rc=$?
  set -e
  reverify=$(echo "$out" | sed -n "s/.*, \([0-9]*\) to re-verify.*/\1/p")
  parts=$(find "$dst" -name ".fsbridge-*.part" | wc -l)
  a=$(diffs -aHAXc -n -i --delete /w/reference/ "$dst/")
  b=$(diffs -rlHDc -n -i --delete /src/ "$dst/")
  c=$(diff -r --no-dereference /src "$dst" 2>&1 | grep -v fifo || true)
  set +e
  fsbridge verify "$id" >/dev/null 2>&1; vrc=$?
  set -e
  st=OK
  if [ $rc -ne 0 ] || [ -n "$a" ] || [ -n "$b" ] || [ -n "$c" ] || [ "$parts" -ne 0 ] || [ $vrc -ne 0 ]; then st=FAIL; fail=1; fi
  echo "kill point $k: killed at $at/$total, resume exit $rc ($reverify re-verified), verify exit $vrc, rsync vs reference: $(echo -n "$a" | grep -c . || true) diff(s), rsync vs source: $(echo -n "$b" | grep -c . || true) diff(s), diff -r: $(echo -n "$c" | grep -c . || true) diff(s), .part left: $parts: $st"
  [ "$st" = OK ] || { echo "$out" | grep -Ev "^ |^AlreadyDone|^Ok" | tail -20; echo "$a"; echo "$b"; echo "$c"; }
done
echo "$killed runs killed"
[ "$killed" -ge 2 ] || { echo "too few runs were actually killed"; fail=1; }
[ $fail -eq 0 ] && echo "crash-resume lab: OK" || { echo "crash-resume lab: FAILED"; exit 1; }
'
