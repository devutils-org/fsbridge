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
# Case-insensitive lookup and FAT UTC-offset oracle (additive mode):
#   make-foreign-fixtures.sh --case-tz-build  <dir>  # fat.img + exfat.img from <dir>/files.txt
#   make-foreign-fixtures.sh --case-tz-oracle <dir>  # answers for <dir>/queries.txt -> <dir>/oracle.tsv
# fat.img: mkfs.vfat + mtools (entries marked `both` and `fat`); exfat.img:
# mkfs.exfat + the kernel exfat driver (entries marked `both`). The
# oracle records what the kernel vfat/exfat drivers (read-only loop mounts,
# with time_offset=), mtools (mtype/mdir) and fsck.exfat answer. The kernel
# drivers are used only if vfat/exfat are already registered in
# /proc/filesystems (no module is ever loaded: /proc/modules is compared
# before and after). --privileged only to attach loop devices to the
# disposable images in <dir>.
if [ "${1:-}" = "--case-tz-build" ] || [ "${1:-}" = "--case-tz-oracle" ]; then
  CT_OUT=$(realpath -m "${2:?dir}")
  mkdir -p "$CT_OUT"
  exec docker run --rm --privileged -e TZ=UTC -e MODE="$1" \
    -e HUID="$(id -u)" -e HGID="$(id -g)" -v "$CT_OUT":/out alpine:latest sh -euc '
apk add -q dosfstools exfatprogs mtools coreutils util-linux >/dev/null
export MTOOLS_SKIP_CHECK=1
cd /out
TAB=$(printf "\t")
cut -d" " -f1 /proc/modules | sort > /tmp/mods.before
KV=no; KX=no
grep -qw vfat /proc/filesystems && KV=yes
grep -qw exfat /proc/filesystems && KX=yes
mnt() { # image fstype options
  # Find + attach can race with other containers: retry on a busy device.
  ro=; [ "$MODE" = --case-tz-oracle ] && ro=-r
  for try in 1 2 3 4 5 6 7 8 9 10; do
    L=$(losetup -f | cut -d" " -f1); [ -b "$L" ] || mknod "$L" b 7 "${L#/dev/loop}"
    losetup $ro "$L" "$1" 2>/dev/null && break
    [ "$try" = 10 ] && { echo "cannot attach a loop device" >&2; exit 5; }
    sleep 1
  done
  mkdir -p /m; mount -t "$2" -o "$3" "$L" /m
}
umnt() { umount /m; losetup -d "$L"; }
if [ "$MODE" = --case-tz-build ]; then
  [ "$KX" = yes ] || { echo "exfat is not registered in /proc/filesystems: cannot build exfat.img" >&2; exit 3; }
  rm -f fat.img exfat.img
  i=0
  while IFS="$TAB" read -r how path; do
    i=$((i+1)); mkdir -p "/s/$how/$(dirname "$path")"
    printf "%s" "$path" > "/s/$how/$path"
    touch -m -d "$(printf "2024-07-15 13:%02d:%02d" $((10+i)) $((2*i+1)))" "/s/$how/$path"
    touch -a -d "$(printf "2024-03-%02d 22:30:00" $((10+i)))" "/s/$how/$path"
  done < files.txt
  # Extra empty files (wide/, trail/), identified by their unique mtime.
  if [ -f extra.txt ]; then
    while IFS="$TAB" read -r how path epoch; do
      mkdir -p "/s/$how/$(dirname "$path")"; : > "/s/$how/$path"
      touch -m -d "@$epoch" "/s/$how/$path"; touch -a -d "@$epoch" "/s/$how/$path"
    done < extra.txt
  fi
  truncate -s 1M fat.img && mkfs.vfat -F 12 -i 0C0FFEE0 -n CASETZ fat.img >/dev/null
  for how in both fat; do
    [ -d "/s/$how" ] || continue
    (cd "/s/$how" && find . -type d ! -name . | sort | while IFS= read -r d; do mmd -i /out/fat.img "::/${d#./}"; done)
    (cd "/s/$how" && find . -type f | sort | while IFS= read -r f; do mcopy -m -i /out/fat.img "$f" "::/${f#./}"; done)
  done
  truncate -s 4M exfat.img && mkfs.exfat -L CASETZ exfat.img >/dev/null
  mnt exfat.img exfat rw,time_offset=0
  cp -r --preserve=timestamps /s/both/. /m/
  [ -d /s/exfat ] && cp -r --preserve=timestamps /s/exfat/. /m/
  sync && umnt
else
  printf "kernel\tvfat\t%s\nkernel\texfat\t%s\n" "$KV" "$KX" > oracle.tsv
  look() { # label
    while IFS= read -r q; do
      if [ -d "/m/$q" ]; then printf "lookup\t%s\t%s\tHIT\t<dir>\n" "$1" "$q"
      elif [ -e "/m/$q" ]; then printf "lookup\t%s\t%s\tHIT\t%s\n" "$1" "$q" "$(cat "/m/$q")"
      else printf "lookup\t%s\t%s\tMISS\t\n" "$1" "$q"; fi
    done < queries.txt >> oracle.tsv
  }
  # Extra lookups: the mtime identifies the file reached.
  xlook() { # label
    [ -f xqueries.txt ] || return 0
    while IFS= read -r q; do
      if [ -e "/m/$q" ]; then printf "xlookup\t%s\t%s\tHIT\t%s\n" "$1" "$q" "$(stat -c %Y "/m/$q")"
      else printf "xlookup\t%s\t%s\tMISS\t\n" "$1" "$q"; fi
    done < xqueries.txt >> oracle.tsv
    ls -1A /m/trail | sed "s/^/xls$TAB$1$TAB/" >> oracle.tsv
  }
  times() { # label offset (wide/ and trail/ are covered by xlook)
    (cd /m && find . \( -path ./wide -o -path ./trail \) -prune -o -type f -print | sort | while IFS= read -r f; do
      printf "time\t%s\t%s\t%s\t%s\n" "$1" "$2" "${f#./}" "$(stat -c "%.9Y$TAB%.9X$TAB%.9W" "$f")"
    done) >> oracle.tsv
  }
  if [ "$KV" = yes ]; then
    for off in 0 120 -330; do
      mnt fat.img vfat "ro,iocharset=ascii,utf8,time_offset=$off"
      [ "$off" = 0 ] && look fat.img && xlook fat.img
      times fat.img "$off"; umnt
    done
  fi
  for img in exfat*.img; do
    if fsck.exfat -n "$img" > /tmp/fsck.out 2>&1 && grep -q ": clean\." /tmp/fsck.out; then st=clean; else st=corrupted; fi
    printf "fsck\t%s\t%s\n" "$img" "$st" >> oracle.tsv
    if [ "$KX" = yes ]; then
      for off in 0 120; do
        mnt "$img" exfat "ro,time_offset=$off"
        [ "$off" = 0 ] && look "$img"
        [ "$off" = 0 ] && [ "$img" = exfat.img ] && xlook "$img"
        times "$img" "$off"; umnt
      done
    fi
  done
  while IFS= read -r q; do
    # mdir succeeds on "<dir>/" only for a directory; mtype prints every
    # file the name matches (several contents = ambiguous name).
    if mdir -i fat.img "::/$q/" >/dev/null 2>&1; then printf "mtools\tfat.img\t%s\tHIT\t<dir>\n" "$q"
    elif r=$(mtype -i fat.img "::/$q" 2>/dev/null); then printf "mtools\tfat.img\t%s\tHIT\t%s\n" "$q" "$r"
    else printf "mtools\tfat.img\t%s\tMISS\t\n" "$q"; fi
  done < queries.txt >> oracle.tsv
  if [ -f xqueries.txt ]; then
    # The mdir lines of the entries mtools matches, joined by "|".
    while IFS= read -r q; do
      if r=$(mdir -i fat.img "::/$q" 2>/dev/null); then
        r=$(printf "%s\n" "$r" | grep -E "[0-9]{4}-[0-9]{2}-[0-9]{2} +[0-9]{1,2}:[0-9]{2}" | paste -sd "|")
        printf "xmtools\t%s\tHIT\t%s\n" "$q" "$r"
      else printf "xmtools\t%s\tMISS\t\n" "$q"; fi
    done < xqueries.txt >> oracle.tsv
  fi
  mdir -i fat.img ::/ | sed "s/^/mdir$TAB/" >> oracle.tsv
fi
cut -d" " -f1 /proc/modules | sort > /tmp/mods.after
if ! cmp -s /tmp/mods.before /tmp/mods.after; then echo "kernel modules changed!" >&2; diff /tmp/mods.before /tmp/mods.after >&2; exit 4; fi
chown -R "$HUID:$HGID" /out
'
fi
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
