#!/usr/bin/env bash
# Build disposable Btrfs images from a dataset directory inside an Alpine
# container, plus independent reference manifests:
#
#   * <img>.oracle.json  — what `btrfs restore` (btrfs-progs' own userspace
#     reader, an implementation independent from FSBridge) extracts from the
#     unmounted image, recorded with the static fsbridge-lab binary;
#   * src.oracle.json    — the source tree as seen by std::fs in the
#     container (same tree mkfs.btrfs --rootdir read);
#   * kernel.oracle.json — the Linux kernel btrfs driver's view of
#     kernel.img while mounted (compressed via per-directory properties,
#     preallocated and sparse files, subvolumes and a snapshot);
#   * <img>.check        — `btrfs check --readonly` output (must be clean).
#
# Images built with mkfs.btrfs --rootdir are never mounted. Only kernel.img
# is loop-mounted, which is why the container runs --privileged: solely to
# attach a loop device to that disposable image file inside the container
# (no host block device is touched, nothing is mounted in the host
# namespace). That step uses the host kernel's btrfs driver, so it runs
# only if btrfs is ALREADY registered in the host kernel (/proc/filesystems):
# otherwise `mount -t btrfs` would make the kernel auto-load the module, and
# this script refuses to cause that (use --no-kernel). A trap detaches the
# loop device and unmounts the image if anything fails in between.
#
# usage: scripts/make-btrfs-fixtures.sh <dataset> <out-dir> <static-fsbridge-lab> [--no-kernel]
set -euo pipefail
SRC=$(realpath "${1:?dataset dir}")
OUT=$(realpath -m "${2:?out dir}")
LAB=$(realpath "${3:?static fsbridge-lab binary}")
KERNEL=1
PRIV=(--privileged)
if [ "${4:-}" = "--no-kernel" ]; then KERNEL=0; PRIV=(); fi
if [ "$KERNEL" = 1 ] && ! grep -qw btrfs /proc/filesystems; then
  echo "btrfs is not registered in the running kernel; mounting kernel.img would" >&2
  echo "auto-load the btrfs module. Refusing: rerun with --no-kernel" >&2
  echo "(FSBRIDGE_BTRFS_NO_KERNEL=1 for the lab test)." >&2
  exit 2
fi
mkdir -p "$OUT"
docker run --rm "${PRIV[@]}" \
  -e TZ=UTC -e HUID="$(id -u)" -e HGID="$(id -g)" -e KERNEL="$KERNEL" \
  -v "$SRC":/src:ro -v "$OUT":/out -v "$LAB":/lab:ro alpine:latest sh -euc '
apk add -q btrfs-progs coreutils util-linux xfsprogs-extra attr >/dev/null
cd /out
# Working copy of the dataset with device nodes added (root in the container).
mkdir -p /w && cp -a /src /w/src
mknod /w/src/modes/chardev c 1 3
mknod /w/src/modes/blockdev b 8 17
stat -c "%n %t %T" /w/src/modes/chardev /w/src/modes/blockdev > devnodes.txt
/lab manifest /w/src > src.oracle.json
# Small subset for mutation fuzzing (committed-size friendly).
mkdir -p /w/small/sparse
cp -a /w/src/text /w/src/links /w/src/xattr /w/src/unicode /w/small/
cp -a /w/src/sparse/all_hole.bin /w/small/sparse/
truncate -s 1M /w/small/sparse/mid.bin
printf "data in the middle of a hole" | dd of=/w/small/sparse/mid.bin bs=1 seek=524288 conv=notrunc 2>/dev/null
head -c 3000 /w/src/small/file_001.dat > /w/small/sparse/random_inline.dat
touch -d @1700000000 /w/small/sparse/mid.bin /w/small/sparse

mk() { # name, mkfs args...
  name=$1; shift
  truncate -s 0 $name.img; truncate -s 300M $name.img
  if ! mkfs.btrfs -f -q "$@" $name.img > $name.mkfs.log 2>&1; then
    echo "mkfs failed for $name: $(cat $name.mkfs.log)"; return 1
  fi
  btrfs check --readonly $name.img > $name.check 2>&1 || { echo "btrfs check FAILED on $name"; cat $name.check; return 1; }
}
oracle() { # name [restore args...]
  name=$1; shift
  mkdir -p /r/$name
  btrfs restore -x -m -S "$@" $name.img /r/$name > $name.restore.log 2>&1
  /lab manifest /r/$name > $name.oracle.json
}
mk default --rootdir /w/src;                                       oracle default
mk n4k-xxhash -n 4096 --csum xxhash --rootdir /w/src \
   --inode-flags nodatasum:binary/random_1m.bin;                   oracle n4k-xxhash
mk n64k-sha256 -n 65536 --csum sha256 --rootdir /w/src;            oracle n64k-sha256
mk blake2 --csum blake2 --rootdir /w/src;                          oracle blake2
mk zlib --compress zlib --rootdir /w/src;                          oracle zlib
mk lzo --compress lzo --rootdir /w/src;                            oracle lzo
mk zstd --compress zstd:9 --rootdir /w/src;                        oracle zstd
mk dup -m dup -d dup --rootdir /w/src;                             oracle dup
mk mixed -M --rootdir /w/src;                                      oracle mixed
mk subvol --rootdir /w/src --subvol rw:many --subvol ro:text --subvol rw:links
oracle subvol
mk defsubvol --rootdir /w/src --subvol default:binary --subvol rw:text
oracle defsubvol            # restore reads the default subvolume (binary)
mkdir -p /r/defsubvol-top && btrfs restore -x -m -S -r 5 defsubvol.img /r/defsubvol-top >/dev/null 2>&1
/lab manifest /r/defsubvol-top > defsubvol-top.oracle.json
btrfs inspect-internal dump-tree -t root defsubvol.img | grep -c "ROOT_ITEM" > defsubvol.roots
# Small images for in-crate mutation fuzzing (shrunk to the minimum).
truncate -s 0 small.img
mkfs.btrfs -f -q --compress lzo -n 4096 --rootdir /w/small --shrink small.img
btrfs check --readonly small.img > small.check 2>&1 || { echo "btrfs check FAILED on small.img"; cat small.check; exit 1; }
/lab manifest /w/small > small.src.oracle.json
mkdir -p /r/small && btrfs restore -x -m -S small.img /r/small > small.restore.log 2>&1
/lab manifest /r/small > small.oracle.json

if [ "$KERNEL" = 1 ]; then
  # Kernel-written image: compression through per-directory properties,
  # preallocated extents, sparse files, subvolume + snapshot.
  truncate -s 0 kernel.img; truncate -s 400M kernel.img
  mkfs.btrfs -f -q -L FSBK kernel.img
  # Same check inside the container (same kernel): never trigger a module load.
  grep -qw btrfs /proc/filesystems || { echo "btrfs not registered in the kernel; refusing to mount"; exit 2; }
  LOOP=
  cleanup() {
    if mountpoint -q /mnt/k 2>/dev/null; then umount /mnt/k || umount -l /mnt/k || true; fi
    if [ -n "$LOOP" ]; then losetup -d "$LOOP" 2>/dev/null || true; fi
  }
  trap cleanup EXIT INT TERM
  LOOP=$(losetup -f)
  [ -b "$LOOP" ] || mknod "$LOOP" b 7 "${LOOP#/dev/loop}"
  losetup "$LOOP" kernel.img
  mkdir -p /mnt/k && mount -t btrfs "$LOOP" /mnt/k
  cp -a /w/src/. /mnt/k/
  for alg in zlib lzo zstd; do
    mkdir /mnt/k/comp-$alg
    btrfs property set /mnt/k/comp-$alg compression $alg
    cp -a /w/src/text /w/src/binary /w/src/small /w/src/sparse /mnt/k/comp-$alg/
    head -c 300000 /w/src/text/lorem.txt > /mnt/k/comp-$alg/compressible.txt || true
    yes "btrfs compression test line" | head -c 2000000 > /mnt/k/comp-$alg/repetitive.txt
    printf "tiny inline compressible %s %s\n" $alg $alg$alg$alg$alg$alg$alg > /mnt/k/comp-$alg/inline.txt
  done
  mkdir /mnt/k/prealloc
  fallocate -l 1M /mnt/k/prealloc/all_prealloc.bin
  fallocate -l 2M /mnt/k/prealloc/mixed.bin
  printf "written in the middle" | dd of=/mnt/k/prealloc/mixed.bin bs=1 seek=1048576 conv=notrunc 2>/dev/null
  fallocate -o 4M -l 1M -n /mnt/k/prealloc/mixed.bin   # prealloc beyond EOF
  truncate -s 50M /mnt/k/prealloc/sparse_tail.bin
  printf end | dd of=/mnt/k/prealloc/sparse_tail.bin bs=1 seek=52428797 conv=notrunc 2>/dev/null
  mknod /mnt/k/modes/bigdev c 300 70000
  stat -c "%n %t %T" /mnt/k/modes/chardev /mnt/k/modes/blockdev /mnt/k/modes/bigdev > kernel.devnodes.txt
  btrfs subvolume create /mnt/k/subv >/dev/null
  cp -a /w/src/links /w/src/xattr /mnt/k/subv/
  btrfs subvolume snapshot -r /mnt/k/subv /mnt/k/snap >/dev/null
  echo modified-after-snapshot > /mnt/k/subv/links/target.txt
  setfattr -n user.after -v snap /mnt/k/subv/xattr/tagged.txt
  sync
  for f in sparse/sparse.bin prealloc/mixed.bin prealloc/all_prealloc.bin prealloc/sparse_tail.bin comp-zstd/sparse/sparse.bin; do
    echo "== $f"; xfs_io -r -c "seek -a -r 0" /mnt/k/$f
  done > kernel.seek.txt
  /lab manifest /mnt/k > kernel.oracle.json
  umount /mnt/k
  losetup -d "$LOOP"
  LOOP=
  trap - EXIT INT TERM
  btrfs check --readonly kernel.img > kernel.check 2>&1 || { echo "btrfs check FAILED on kernel.img"; cat kernel.check; exit 1; }
fi
chown "$HUID:$HGID" /out/*
ls -la /out
'
