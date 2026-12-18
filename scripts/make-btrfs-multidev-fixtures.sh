#!/usr/bin/env bash
# Build disposable multi-device Btrfs volumes (RAID1, RAID10, RAID0,
# RAID1C3, SINGLE data over two devices, RAID5) inside an Alpine container
# and record what the Linux kernel driver sees in them:
#
#   * <name>.top.json        — manifest of the read-only kernel mount (top
#                              level, subvolumes and snapshots as directories);
#   * <name>.sv-<id>.json    — manifest of each subvolume mounted alone
#                              (`-o ro,subvol=<path>`);
#   * <name>.subvols.txt     — `btrfs subvolume list -p -u -q`, and
#     <name>.subvols-ro.txt    `btrfs subvolume list -r` (read-only ones);
#   * <name>.check           — `btrfs check --readonly` (must be clean);
#   * <name>.<i>.img         — the member images, devid = i.
#
# mkfs.btrfs --rootdir only handles one device, so the volumes are populated
# through the kernel driver: each disposable image file is attached to a loop
# device INSIDE the container (that is the only reason for --privileged; no
# host block device is touched, nothing is mounted in the host namespace).
# This needs btrfs ALREADY registered in the host kernel (/proc/filesystems):
# the script refuses to make the kernel auto-load the module. A trap
# unmounts, makes the kernel forget the loop devices (`btrfs device scan
# --forget`) and detaches them if anything fails.
#
# usage: scripts/make-btrfs-multidev-fixtures.sh <dataset> <out-dir> <static-fsbridge-lab> [--small]
#   --small: only the tiny raid1/raid10 volumes committed as test fixtures.
set -euo pipefail
SRC=$(realpath "${1:?dataset dir}")
OUT=$(realpath -m "${2:?out dir}")
LAB=$(realpath "${3:?static fsbridge-lab binary}")
SMALL=0; [ "${4:-}" = --small ] && SMALL=1
if ! grep -qw btrfs /proc/filesystems; then
  echo "btrfs is not registered in the running kernel; mounting would auto-load" >&2
  echo "the btrfs module. Refusing." >&2
  exit 2
fi
mkdir -p "$OUT"
docker run --rm --privileged \
  -e TZ=UTC -e HUID="$(id -u)" -e HGID="$(id -g)" -e SMALL="$SMALL" \
  -v "$SRC":/src:ro -v "$OUT":/out -v "$LAB":/lab:ro alpine:latest sh -euc '
apk add -q btrfs-progs coreutils util-linux attr >/dev/null
grep -qw btrfs /proc/filesystems || { echo "btrfs not registered in the kernel; refusing to mount"; exit 2; }
cd /out
LOOPS=""
cleanup() {
  if mountpoint -q /mnt/v 2>/dev/null; then umount /mnt/v || umount -l /mnt/v || true; fi
  for l in $LOOPS; do btrfs device scan --forget "$l" 2>/dev/null || true; losetup -d "$l" 2>/dev/null || true; done
  LOOPS=""
}
trap cleanup EXIT INT TERM
mkdir -p /mnt/v

attach() { # image -> loop device path (retried: other labs may race for it)
  for try in 1 2 3 4 5; do
    l=$(losetup -f | cut -d" " -f1)
    [ -b "$l" ] || mknod "$l" b 7 "${l#/dev/loop}"
    if losetup "$l" "$1" 2>/dev/null; then echo "$l"; return 0; fi
    sleep 1
  done
  echo "cannot attach $1" >&2; return 1
}
mount_ro() { # opts
  umount /mnt/v 2>/dev/null || true
  mount -t btrfs -o "ro,$DEVOPT${1:+,$1}" "$FIRST" /mnt/v
}

# build <name> <ndev> <size> <populate-fn> <mkfs args...>
build() {
  name=$1; n=$2; size=$3; pop=$4; shift 4
  devs=""; DEVOPT=""; FIRST=""
  i=1
  while [ $i -le $n ]; do
    img=$name.$i.img
    truncate -s 0 $img; truncate -s $size $img
    l=$(attach $img)
    LOOPS="$LOOPS $l"
    devs="$devs $l"
    DEVOPT="${DEVOPT:+$DEVOPT,}device=$l"
    [ -n "$FIRST" ] || FIRST=$l
    i=$((i+1))
  done
  mkfs.btrfs -f -q "$@" $devs > $name.mkfs.log 2>&1 || { echo "mkfs failed for $name"; cat $name.mkfs.log; exit 1; }
  mount -t btrfs -o "$DEVOPT" "$FIRST" /mnt/v
  $pop
  sync
  umount /mnt/v
  mount_ro ""
  /lab manifest /mnt/v > $name.top.json
  btrfs subvolume list -p -u -q /mnt/v > $name.subvols.txt
  btrfs subvolume list -r /mnt/v > $name.subvols-ro.txt
  btrfs filesystem df /mnt/v > $name.df.txt
  # Each subvolume alone, as the kernel mounts it.
  sed -n "s/^ID \([0-9]*\) .* path \(.*\)$/\1 \2/p" $name.subvols.txt > /tmp/svs
  while read -r id p; do
    mount_ro "subvol=$p"
    /lab manifest /mnt/v > $name.sv-$id.json
  done < /tmp/svs
  umount /mnt/v
  btrfs check --readonly $FIRST > $name.check 2>&1 || { echo "btrfs check FAILED on $name"; cat $name.check; exit 1; }
  for l in $devs; do btrfs device scan --forget "$l" 2>/dev/null || true; losetup -d "$l"; done
  LOOPS=""
  echo "$name: $(cat $name.df.txt | tr "\n" " ")"
}

full() {
  cp -a /src/. /mnt/v/
  mkdir /mnt/v/comp
  btrfs property set /mnt/v/comp compression zstd
  cp -a /src/text /src/binary /mnt/v/comp/
  btrfs subvolume create /mnt/v/sv >/dev/null
  cp -a /src/links /src/xattr /src/binary /mnt/v/sv/
  mkdir -p /mnt/v/dir/inner /mnt/v/snaps
  btrfs subvolume create /mnt/v/dir/inner/nested >/dev/null
  cp -a /src/text /mnt/v/dir/inner/nested/
  btrfs subvolume create /mnt/v/sv/child >/dev/null
  echo "in a subvolume inside a subvolume" > /mnt/v/sv/child/note.txt
  btrfs subvolume snapshot -r /mnt/v/sv /mnt/v/snaps/sv-ro >/dev/null
  btrfs subvolume snapshot /mnt/v/sv /mnt/v/snaps/sv-rw >/dev/null
  echo modified-after-snapshot > /mnt/v/sv/links/target.txt
  rm -f /mnt/v/sv/binary/random_1m.bin
  echo "only in the writable snapshot" > /mnt/v/snaps/sv-rw/extra.txt
}
tiny() {
  mkdir -p /mnt/v/text
  printf "hello multi-device\n" > /mnt/v/text/hello.txt
  ln /mnt/v/text/hello.txt /mnt/v/text/hardlink.txt
  setfattr -n user.tag -v raid /mnt/v/text/hello.txt
  printf "short inline file" > /mnt/v/text/inline.txt
  mkfifo /mnt/v/text/fifo
  touch -d @1600000000 /mnt/v/text/inline.txt
  seq 1 60000 > /mnt/v/seq.txt           # 350 KB, crosses several 64 KiB stripes
  btrfs subvolume create /mnt/v/sv >/dev/null
  seq 200000 202000 > /mnt/v/sv/seq2.txt
  ln -s ../seq.txt /mnt/v/sv/link
  btrfs subvolume snapshot -r /mnt/v/sv /mnt/v/snap >/dev/null
  echo after > /mnt/v/sv/after.txt
  touch -d @1700000000 /mnt/v/seq.txt /mnt/v/sv/seq2.txt /mnt/v/sv/after.txt
}
r5() {
  cp -a /src/binary /mnt/v/
}

if [ "$SMALL" = 1 ]; then
  build tiny-raid1 2 128M tiny -d raid1 -m raid1 --nodesize 4096
  build tiny-raid10 4 128M tiny -d raid10 -m raid1 --nodesize 4096
else
  build raid1   2 300M full -d raid1 -m raid1
  build raid10  4 300M full -d raid10 -m raid1
  build raid0   2 300M full -d raid0 -m raid1
  build raid1c3 3 300M full -d raid1c3 -m raid1c3
  build single2 2 300M full -d single -m raid1
  build raid5   3 200M r5   -d raid5 -m raid1
fi
trap - EXIT INT TERM
chown "$HUID:$HGID" /out/*
ls -la /out | grep -c img
'
