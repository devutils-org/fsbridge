#!/usr/bin/env bash
# Build disposable HFS+ / HFSX images and their independent oracles inside a
# throw-away Alpine container. Nothing is mounted in the host namespace and
# no host block device is touched; no kernel module is needed (HFS+ is
# never mounted by a kernel driver):
#
#   * hybrid.iso      ISO9660/HFS+ hybrid written by xorriso (libisofs's
#                     HFS+ writer) from <dataset>, inside an Apple Partition Map;
#   * plain.img       empty HFS+ volume, mkfs.hfsplus (hfsprogs);
#   * jnl.img         empty journaled HFS+ volume, mkfs.hfsplus -J;
#   * hfsx.img        empty journaled case-sensitive HFSX volume, mkfs.hfsplus -s -J;
#   * <name>.oracle.json  for the hybrid image and the optional extra images
#                     given in <extra-dir> (e.g. the dfvfs test images): what
#                     hfsfuse (an independent HFS+ implementation, FUSE,
#                     read-only) shows, as a `fsbridge-lab manifest`;
#   * <name>.tsk.txt  for every image: The Sleuth Kit's view (`fsstat` and
#                     `fls -a -r -p`), a second independent implementation.
#                     hfsfuse 0.x hangs on the empty volumes made by
#                     mkfs.hfsplus, so those are checked with TSK only;
#   * <name>.fsck.txt fsck.hfsplus -n verdict on the mkfs and extra images.
#
# The container gets /dev/fuse and CAP_SYS_ADMIN (for the FUSE mount of
# hfsfuse inside the container); it is NOT --privileged. hfsfuse does not
# parse Apple Partition Maps, so the HFS+ partition is first copied out of
# the APM image with dd.
#
# usage: scripts/make-hfsplus-fixtures.sh <dataset-dir> <out-dir> <static-fsbridge-lab> [<extra-dir>]
set -euo pipefail
SRC=$(realpath "${1:?dataset dir}")
OUT=$(realpath -m "${2:?out dir}")
LAB=$(realpath "${3:?static fsbridge-lab binary}")
EXTRA=${4:+$(realpath "$4")}
mkdir -p "$OUT"
VOLS=(-v "$SRC":/src:ro -v "$OUT":/out -v "$LAB":/lab:ro)
if [ -n "$EXTRA" ]; then VOLS+=(-v "$EXTRA":/extra:ro); fi
docker run --rm --device /dev/fuse --cap-add SYS_ADMIN --security-opt apparmor=unconfined \
  -e TZ=UTC -e HUID="$(id -u)" -e HGID="$(id -g)" "${VOLS[@]}" alpine:latest sh -euc '
apk add -q xorriso hfsprogs hfsfuse fuse coreutils sleuthkit >/dev/null
cd /out
rm -f hybrid.iso plain.img jnl.img hfsx.img ./*.oracle.json ./*.fsck.txt ./*.tsk.txt ./*.part

# Copy the first Apple_HFS partition of an APM image to <out>, or the image
# itself if it has no APM.
hfs_part() {
  img=$1 out=$2
  if [ "$(dd if="$img" bs=1 count=2 2>/dev/null)" != ER ]; then cp "$img" "$out"; return; fi
  bs=$(od -An -tu2 --endian=big -j 2 -N 2 "$img" | tr -d " ")
  i=1
  while [ $i -le 64 ]; do
    [ "$(dd if="$img" bs=1 skip=$((bs*i)) count=2 2>/dev/null)" = PM ] || break
    type=$(dd if="$img" bs=1 skip=$((bs*i+48)) count=32 2>/dev/null | tr -d "\000")
    if [ "$type" = Apple_HFS ] || [ "$type" = Apple_HFSX ]; then
      start=$(od -An -tu4 --endian=big -j $((bs*i+8)) -N 4 "$img" | tr -d " ")
      count=$(od -An -tu4 --endian=big -j $((bs*i+12)) -N 4 "$img" | tr -d " ")
      dd if="$img" of="$out" bs="$bs" skip="$start" count="$count" 2>/dev/null
      return
    fi
    i=$((i+1))
  done
  echo "no Apple_HFS partition in $img" >&2; exit 1
}

# The Sleuth Kit view of an image (volume info + recursive listing).
tsk() {
  img=$1 name=$2
  hfs_part "$img" "/tmp/$name.part"
  { fsstat -f hfs "/tmp/$name.part"; echo "=== fls"; fls -f hfs -a -r -p "/tmp/$name.part" 2>&1 || echo "=== fls exit status $?"; } > "/out/$name.tsk.txt"
  rm -f "/tmp/$name.part"
}

# hfsfuse view of an image as a fsbridge-lab manifest.
oracle() {
  img=$1 name=$2
  hfs_part "$img" "/tmp/$name.part"
  mkdir -p /m
  hfsfuse "/tmp/$name.part" /m
  timeout -s KILL 600 /lab manifest /m > "/out/$name.oracle.json" || { echo "hfsfuse oracle failed for $name" >&2; pkill -9 hfsfuse; umount -l /m; exit 1; }
  umount /m
  rm -f "/tmp/$name.part"
}

xorriso -as mkisofs -quiet -hfsplus -V FSBHYBRID -o hybrid.iso /src
oracle hybrid.iso hybrid
tsk hybrid.iso hybrid

for v in plain jnl hfsx; do truncate -s 32M $v.img; done
mkfs.hfsplus -v Plain plain.img >/dev/null
mkfs.hfsplus -J -v Journaled jnl.img >/dev/null
mkfs.hfsplus -s -J -v CaseSensitive hfsx.img >/dev/null
for v in plain jnl hfsx; do
  fsck.hfsplus -n -f $v.img > $v.fsck.txt 2>&1 || true
  tsk $v.img $v
done

if [ -d /extra ]; then
  for f in /extra/*; do
    [ -f "$f" ] || continue
    n=$(basename "$f"); n=${n%.*}
    oracle "$f" "extra-$n"
    tsk "$f" "extra-$n"
    cp "$f" /tmp/fsck.img && { fsck.hfsplus -n -f /tmp/fsck.img > "extra-$n.fsck.txt" 2>&1 || true; }
    rm -f /tmp/fsck.img
  done
fi
chown "$HUID:$HGID" /out/*
ls -la /out
'
