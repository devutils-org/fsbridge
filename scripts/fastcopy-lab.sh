#!/usr/bin/env bash
# Host -> host `--fast-copy` lab (ADR 0011), in a throw-away Alpine container.
#
# For each filesystem (tmpfs, ext4, Btrfs, XFS) a disposable image file is
# created under <out-dir>, formatted, loop-attached and mounted INSIDE the
# container (hence --privileged: solely to attach loop devices to those
# image files; no host block device is touched, nothing is mounted in the
# host namespace). A filesystem is used only if the host kernel ALREADY has
# it registered (/proc/filesystems): mounting it would otherwise make the
# kernel auto-load a module, which this script refuses to cause (the row is
# reported as SKIPPED). A trap unmounts and detaches everything on exit.
#
# On each filesystem the same tree is copied with `fsbridge copy
# --fast-copy never|auto|reflink` at `--verify fast` and `verified`, and
# checked against independent tools:
#   * content: `sha256sum` of every file (coreutils) against the source;
#   * reflink oracle: `cp --reflink=always` (coreutils) succeeds exactly
#     where FSBridge reports clones;
#   * extent sharing: `filefrag -v` (FIEMAP "shared" flag) on the big file;
#   * timing: median of 3 wall-clock runs of copy + sync (source in the
#     page cache: it measures the copy, not the source device).
# Plus one cross-filesystem copy (tmpfs -> Btrfs) where cloning must fail
# with EXDEV and FSBridge must fall back.
#
# Output: <out-dir>/results.tsv, one row per copy:
#   fs mode verify seconds cloned kernel streamed files_with_data data_ok shared_extents cp_reflink
#
# usage: scripts/fastcopy-lab.sh <static-fsbridge> <out-dir> [big-file-MiB]
set -euo pipefail
FSB=$(realpath "${1:?static fsbridge binary}")
OUT=$(realpath -m "${2:?out dir}")
BIG=${3:-256}
mkdir -p "$OUT"
docker run --rm --privileged -e BIG="$BIG" \
  -v "$FSB":/fsb:ro -v "$OUT":/out alpine:latest sh -euc '
apk add -q coreutils util-linux e2fsprogs e2fsprogs-extra btrfs-progs xfsprogs jq >/dev/null
export FSBRIDGE_STATE_DIR=/tmp/state
MNTS=""; LOOPS=""
cleanup() {
  for m in $MNTS; do umount "$m" 2>/dev/null || umount -l "$m" 2>/dev/null || true; done
  for l in $LOOPS; do losetup -d "$l" 2>/dev/null || true; done
  rm -f /out/*.img
}
trap cleanup EXIT INT TERM
registered() { grep -qw "$1" /proc/filesystems; }

# Source tree: one big random file, small files, an empty file.
mkdir -p /data/src/small
head -c "${BIG}M" /dev/urandom > /data/src/big.bin
i=0; while [ $i -lt 200 ]; do head -c $(( (i * 997) % 70000 + 1 )) /dev/urandom > /data/src/small/f$i; i=$((i+1)); done
: > /data/src/empty
WITH_DATA=$(find /data/src -type f -size +0 | wc -l)
(cd /data/src && find . -type f -exec sha256sum {} + | sort -k2) > /data/src.sha

mount_fs() { # fs -> echo mountpoint
  fs=$1; mp=/mnt/$fs; mkdir -p $mp
  if [ $fs = tmpfs ]; then
    mount -t tmpfs -o size=$(( BIG * 5 + 512 ))m tmpfs $mp
  else
    img=/out/$fs.img
    truncate -s 0 $img; truncate -s $(( BIG * 5 + 1024 ))M $img
    case $fs in
      ext4)  mkfs.ext4 -q -F $img ;;
      btrfs) mkfs.btrfs -q -f $img ;;
      xfs)   mkfs.xfs -q -f -m reflink=1 $img ;;
    esac
    # `losetup -f` may print "/dev/loopN (lost)" when the node is missing
    # from the container /dev; other labs may grab the same device: retry.
    n=0
    while :; do
      l=$(losetup -f | cut -d" " -f1)
      [ -b "$l" ] || mknod "$l" b 7 "${l#/dev/loop}"
      if losetup "$l" $img 2>/dev/null; then break; fi
      n=$((n+1)); [ $n -lt 5 ] || { echo "cannot attach a loop device" >&2; exit 1; }
      sleep 1
    done
    LOOPS="$LOOPS $l"
    mount -t $fs "$l" $mp
  fi
  MNTS="$mp $MNTS"
}

row() { # fs mode verify src_dir dst_dir
  fs=$1 mode=$2 verify=$3 s=$4 d=$5
  # Median of 3 runs of (copy + sync): the sync makes the destination
  # writes count, which is where a clone differs from a copy.
  : > /tmp/times
  for rep in 1 2 3; do
    rm -rf "$d"; sync
    t0=$(date +%s.%N)
    /fsb copy --json -q --no-journal --fast-copy $mode --verify $verify "$s" "$d" > /tmp/r.json || true
    sync
    t1=$(date +%s.%N)
    st=$(jq -r .status /tmp/r.json)
    [ "$st" = success ] || { echo "copy failed on $fs/$mode/$verify: $(head -c 2000 /tmp/r.json)" >&2; exit 1; }
    awk "BEGIN{print $t1-$t0}" >> /tmp/times
  done
  secs=$(sort -n /tmp/times | sed -n 2p)
  fc=$(jq -r "[.totals.fast_copy.cloned // 0, .totals.fast_copy.kernel_copied // 0, .totals.fast_copy.streamed // 0] | @tsv" /tmp/r.json)
  if (cd "$d" && sha256sum -c --quiet /data/src.sha >/dev/null 2>&1) && \
     [ "$(cd "$d" && find . -type f | wc -l)" = "$(wc -l < /data/src.sha)" ]; then ok=1; else ok=0; fi
  shared=$(filefrag -v "$d/big.bin" 2>/dev/null | grep -c shared || true)
  if cp --reflink=always "$s/big.bin" "$(dirname "$d")/cp-reflink.probe" 2>/dev/null; then cpr=1; else cpr=0; fi
  rm -f "$(dirname "$d")/cp-reflink.probe"
  printf "%s\t%s\t%s\t%.3f\t%s\t%s\t%s\t%s\t%s\n" "$fs" "$mode" "$verify" \
    "$secs" \
    "$fc" "$WITH_DATA" "$ok" "$shared" "$cpr" >> /out/results.tsv
  rm -rf "$d"
}

: > /out/results.tsv
for fs in tmpfs ext4 btrfs xfs; do
  if ! registered $fs; then
    printf "%s\tSKIPPED\t-\t-\t-\t-\t-\t-\t-\t-\t-\n" "$fs" >> /out/results.tsv
    echo "SKIPPED: $fs is not registered in the running kernel (would auto-load a module)" >&2
    continue
  fi
  mount_fs $fs
  mp=/mnt/$fs
  cp -a /data/src $mp/src
  for verify in fast verified; do
    for mode in never auto reflink; do
      row $fs $mode $verify $mp/src $mp/dst
    done
  done
done
# Cross-filesystem: tmpfs source, Btrfs destination (FICLONE: EXDEV).
if registered btrfs; then
  for mode in auto reflink; do row tmpfs-to-btrfs $mode verified /mnt/tmpfs/src /mnt/btrfs/xdst; done
fi
uname -r > /out/kernel.txt
'
cat "$OUT/results.tsv"
