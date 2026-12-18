#!/usr/bin/env bash
# Build disposable FAT12/FAT16/FAT32/exFAT/NTFS images from a dataset
# directory, inside an Alpine container: mtools for FAT (no mount), the
# kernel exfat driver on a loop device for exFAT, ntfs-3g for NTFS. The
# container is --privileged only to attach a loop device to the disposable
# exfat.img file; no other block device is touched and nothing is mounted in
# the host mount namespace.
#
# usage: scripts/make-foreign-fixtures.sh <fat-safe-dataset> <out-dir> [<full-dataset> <static-fsbridge-lab>]
#
# With the optional arguments, also builds ntfs-full.img from the full
# dataset through ntfs-3g (hard links, symlinks, user xattrs as named
# streams, sparse files, hostile names) and records what ntfs-3g itself
# shows for the mounted volume in ntfs-full.oracle.json (an independent
# reference: same manifest format, different NTFS implementation).
set -euo pipefail
SRC=$(realpath "${1:?dataset dir}")
OUT=$(realpath -m "${2:?out dir}")
FULL=${3:+$(realpath "$3")}
LAB=${4:+$(realpath "$4")}
mkdir -p "$OUT"
EXTRA=()
if [ -n "$FULL" ]; then EXTRA=(-v "$FULL":/full:ro -v "$LAB":/lab:ro); fi
docker run --rm --privileged \
  -e TZ=UTC -e HUID="$(id -u)" -e HGID="$(id -g)" \
  -v "$SRC":/src:ro -v "$OUT":/out "${EXTRA[@]}" alpine:latest sh -euc '
apk add -q dosfstools exfatprogs mtools ntfs-3g ntfs-3g-progs coreutils util-linux >/dev/null
export MTOOLS_SKIP_CHECK=1
cd /out
rm -f fat12.img fat16.img fat32.img exfat.img ntfs.img
# FAT12: small subset (2 MiB, 512 B clusters => < 4085 clusters)
truncate -s 2M fat12.img && mkfs.vfat -F 12 -s 1 -n FSB12 -i 12345678 fat12.img >/dev/null
mcopy -i fat12.img -s -m -Q /src/text /src/small ::/
# FAT16 / FAT32: everything except the (large once densified) sparse dir
truncate -s 64M fat16.img && mkfs.vfat -F 16 -n FSB16 -i 1234ABCD fat16.img >/dev/null
truncate -s 160M fat32.img && mkfs.vfat -F 32 -n FSB32 -i 0BADF00D fat32.img >/dev/null
for img in fat16.img fat32.img; do
  for e in /src/*; do [ "$(basename $e)" = sparse ] || mcopy -i $img -s -m -Q "$e" ::/ ; done
done
# exFAT (kernel driver) and NTFS (ntfs-3g)
truncate -s 160M exfat.img && mkfs.exfat -L FSBX exfat.img >/dev/null
# exFAT is populated through the kernel exfat driver on a loop device of the
# disposable image (the container runs --privileged for this reason only).
LOOP=$(losetup -f)
[ -b "$LOOP" ] || mknod "$LOOP" b 7 "${LOOP#/dev/loop}"
losetup "$LOOP" exfat.img
mkdir -p /mnt/x && mount -t exfat "$LOOP" /mnt/x
cp -r --preserve=timestamps /src/. /mnt/x/ && sync && umount /mnt/x
losetup -d "$LOOP"
truncate -s 160M ntfs.img && mkntfs -q -F -f -L FSBN ntfs.img >/dev/null
mkdir -p /mnt/n && ntfs-3g ntfs.img /mnt/n && cp -r --preserve=timestamps /src/. /mnt/n/ && sync && umount /mnt/n
# Small NTFS image for mutation fuzzing.
rm -f ntfs-small.img; truncate -s 4M ntfs-small.img && mkntfs -q -F -f -c 1024 -L FSBS ntfs-small.img >/dev/null
ntfs-3g ntfs-small.img /mnt/n && cp -r --preserve=timestamps /src/text /src/small /src/unicode /mnt/n/ && sync && umount /mnt/n
if [ -d /full ]; then
  rm -f ntfs-full.img ntfs-full.oracle.json ntfs-full.cp.log
  truncate -s 256M ntfs-full.img && mkntfs -q -F -f -L FSBFULL ntfs-full.img >/dev/null
  ntfs-3g -o streams_interface=xattr ntfs-full.img /mnt/n
  # Unrepresentable entries (non-UTF-8 names, ownership...) fail here; the
  # oracle below records what really landed on the volume.
  cp -a --sparse=always /full/. /mnt/n/ 2> ntfs-full.cp.log || true
  sync
  /lab manifest /mnt/n > ntfs-full.oracle.json
  umount /mnt/n
fi
chown "$HUID:$HGID" /out/*
ls -la /out
'
