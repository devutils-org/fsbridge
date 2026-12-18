#!/usr/bin/env bash
# Build disposable NTFS images exercising LZNT1 compression, sparse files and
# case-insensitive names, written by ntfs-3g inside a throw-away Alpine
# container, plus what ntfs-3g / ntfsprogs report about them (the oracle):
#
#   ntfs-feat.img          128 MiB volume (4 KiB clusters)
#   ntfs-feat-small.img      8 MiB volume (same content minus the big files),
#                          for in-memory mutation fuzzing
#   <img>.attrs            "<hex NTFS attributes>\t<path>" per entry, as
#                          ntfs-3g reports them (system.ntfs_attrib_be)
#   <img>.sha256           sha256sum of every regular file read back through
#                          a fresh read-only ntfs-3g mount (what is on disk)
#   <img>.sha256-session   the same, read in the writing session (ntfs-3g
#                          may serve it from its caches: informative)
#   <img>.lookups          if <out-dir>/lookups.query exists (one relative
#                          path per line): the MFT record each query resolves
#                          to under `lowntfs-3g -o ignore_case`, or "-"
#   <img>.ntfsinfo         `ntfsinfo -v -F <path>` dumps (runlists, sizes,
#                          valid data length) for every regular file
#
# Layout of the volume (copied from <src-dir>):
#   /comp     directory with the compressed attribute set (0x800) before the
#             files are copied, volume mounted with `-o compression`
#   /sparse   copied with `cp --sparse=always`
#   /case     plain files with mixed-case / non-ASCII names
#
# The container runs --privileged only because ntfs-3g needs /dev/fuse to
# mount the disposable image file; no host block device is touched and
# nothing is mounted in the host mount namespace.
#
# usage: scripts/make-ntfs-feature-fixtures.sh <src-dir> <out-dir>
set -euo pipefail
SRC=$(realpath "${1:?source dir}")
OUT=$(realpath -m "${2:?out dir}")
mkdir -p "$OUT"
docker run --rm --privileged \
  -e TZ=UTC -e HUID="$(id -u)" -e HGID="$(id -g)" \
  -v "$SRC":/src:ro -v "$OUT":/out alpine:latest sh -euc '
apk add -q ntfs-3g ntfs-3g-progs attr coreutils findutils >/dev/null
cd /out
build() { # <image> <size> <big:0|1>
  img=$1
  rm -f "$img" "$img.attrs" "$img.sha256" "$img.sha256-session" "$img.ntfsinfo" "$img.lookups"
  truncate -s "$2" "$img" && mkntfs -q -F -f -c 4096 -L FSBFEAT "$img" >/dev/null 2>&1
  mkdir -p /mnt/n && ntfs-3g -o compression,streams_interface=xattr "$img" /mnt/n
  mkdir /mnt/n/comp
  setfattr -n system.ntfs_attrib_be -v 0x00000800 /mnt/n/comp
  if [ "$3" = 1 ]; then
    cp -r --preserve=timestamps /src/comp/. /mnt/n/comp/
    cp -r --sparse=always --preserve=timestamps /src/sparse /mnt/n/
  else
    for f in /src/comp/*; do
      case "$f" in */big_*) ;; *) cp -r --preserve=timestamps "$f" /mnt/n/comp/ ;; esac
    done
    mkdir /mnt/n/sparse
    for f in /src/sparse/*; do
      case "$f" in */big_*) ;; *) cp --sparse=always --preserve=timestamps "$f" /mnt/n/sparse/ ;; esac
    done
  fi
  # A file made sparse in place inside the compressed directory.
  truncate -s 3M /mnt/n/comp/holey_in_comp.bin
  printf "middle of a compressed sparse file" | dd of=/mnt/n/comp/holey_in_comp.bin bs=1 seek=1500000 conv=notrunc 2>/dev/null
  cp -r --preserve=timestamps /src/case /mnt/n/
  sync
  # Checksums as seen in the writing session (may come from ntfs-3g caches).
  (cd /mnt/n && find comp sparse case -type f -print0 | sort -z | xargs -0 sha256sum) > "$img.sha256-session"
  umount /mnt/n
  # The oracle: a fresh read-only ntfs-3g mount, i.e. what is on disk.
  ntfs-3g -o ro,streams_interface=xattr "$img" /mnt/n
  (cd /mnt/n && find comp sparse case -print | sort | while read -r p; do
     printf "%s\t%s\n" "$(getfattr --only-values -n system.ntfs_attrib_be "$p" 2>/dev/null | od -An -tx1 | tr -d " \n")" "$p"
   done) > "$img.attrs"
  (cd /mnt/n && find comp sparse case -type f -print0 | sort -z | xargs -0 sha256sum) > "$img.sha256"
  umount /mnt/n
  # Case-insensitive lookups as lowntfs-3g resolves them with ignore_case
  # (it uses the volume $UpCase table): "<inode or ->\t<query>".
  if [ -f /out/lookups.query ]; then
    lowntfs-3g -o ro,ignore_case "$img" /mnt/n
    while IFS= read -r q; do
      printf "%s\t%s\n" "$(stat -c %i "/mnt/n/$q" 2>/dev/null || echo -)" "$q"
    done < /out/lookups.query > "$img.lookups"
    umount /mnt/n
  fi
  # ntfsprogs view of the unmounted volume (libntfs-3g runlist decoding).
  awk -F"  " "{print \$2}" "$img.sha256" | sed "s/^ //" | while read -r p; do
    echo "=== /$p"
    ntfsinfo -v -F "/$p" "$img" 2>&1
  done > "$img.ntfsinfo"
}
build ntfs-feat.img 128M 1
build ntfs-feat-small.img 8M 0
chown "$HUID:$HGID" /out/*
ls -la /out
'
