#!/usr/bin/env bash
# Build disposable XFS images for the fsbridge-xfs lab, inside a throw-away
# Alpine container, with xfsprogs only (mkfs.xfs -p file=<dir> populates the
# image from a directory without mounting anything; no loop device, no
# kernel XFS driver, no privileges beyond CAP_SYS_ADMIN, which xfs_db rdump
# needs to restore trusted.* xattrs in the container's own tmpfs).
#
# usage: scripts/make-xfs-fixtures.sh <dataset-dir> <out-dir> <static-fsbridge-lab>
#
# Outputs in <out-dir>:
#   <variant>.img            the images (sparse files, 400 MiB apparent size)
#   <variant>.repair         `xfs_repair -n` output; first line "rc=N"
#   <variant>.rdump.json     manifest (fsbridge-lab format) of what `xfs_db
#                            rdump` (libxfs, an independent implementation)
#                            extracts from the image: the oracle
#   <variant>.formats        xfs_db view of the on-disk format of selected
#                            inodes (data/attr fork formats, block magics)
#   <variant>.patched        present if the unwritten-extent patch was applied
#   src.json / src512.json   manifests of the exact trees given to mkfs
#   src.xattrs               getfattr dump (all namespaces, hex) of xfs_extra/
#   <variant>.rdump.xattrs   same dump of the rdump output
#   bad-symlink-1k.img       deliberately broken image (see the end of the script)
#   variants.txt             "<name> <tree> <mkfs options>" per variant
set -euo pipefail
SRC=$(realpath "${1:?dataset dir}")
OUT=$(realpath -m "${2:?out dir}")
LAB=$(realpath "${3:?static fsbridge-lab binary}")
mkdir -p "$OUT"
docker run --rm --cap-add SYS_ADMIN --tmpfs /work:exec,size=3g \
  -e TZ=UTC -e HUID="$(id -u)" -e HGID="$(id -g)" \
  -v "$SRC":/src:ro -v "$OUT":/out -v "$LAB":/lab:ro alpine:latest sh -euc '
apk add -q xfsprogs xfsprogs-extra attr acl coreutils >/dev/null
cd /work
cp -a /src /work/src
X=/work/src/xfs_extra
mkdir -p $X
# --- attribute fork formats -------------------------------------------------
echo node > $X/attr_node.txt
i=0; while [ $i -lt 300 ]; do
  setfattr -n user.attr_$(printf %04d $i) -v "value-$i-$(printf %040d $i)" $X/attr_node.txt
  i=$((i+1)); done
seq 1 40000 | tr -d "\n" > /work/pat
echo remote > $X/attr_remote.txt
setfattr -n user.remote_5k -v "$(head -c 5000 /work/pat)" $X/attr_remote.txt
setfattr -n user.remote_64k -v "$(head -c 65536 /work/pat)" $X/attr_remote.txt
setfattr -n user.small -v s $X/attr_remote.txt
echo ns > $X/namespaces.txt
setfattr -n user.u -v user-ns $X/namespaces.txt
setfattr -n trusted.t -v trusted-ns $X/namespaces.txt
setfattr -n security.s -v security-ns $X/namespaces.txt
echo acl > $X/acl.txt
setfacl -m u:1234:rwx,g:55:r $X/acl.txt
mkdir $X/acl_dir
setfacl -d -m u:4321:rx $X/acl_dir
setfacl -m g:77:rwx $X/acl_dir
# --- symlinks: local and remote (one remote block even at 1 KiB on v5) -----
ln -s "$(head -c 500 /work/pat)" $X/link_500
ln -s "$(head -c 968 /work/pat)" $X/link_968
# --- directory formats ------------------------------------------------------
mkdir $X/blockdir
i=0; while [ $i -lt 60 ]; do : > $X/blockdir/name_$(printf %08d $i); i=$((i+1)); done
mkdir $X/bigdir
i=0; while [ $i -lt 3000 ]; do
  echo $i > $X/bigdir/entry_with_a_rather_long_name_$(printf %06d $i); i=$((i+1)); done
# --- data fork formats: many extents (btree), unwritten target --------------
i=0; while [ $i -lt 600 ]; do
  printf "island %06d" $i | dd of=$X/frag.bin bs=4096 seek=$((i*2)) conv=notrunc 2>/dev/null
  i=$((i+1)); done
head -c 65536 /dev/zero | tr "\0" A > $X/unwritten.bin
head -c 65536 /dev/zero | tr "\0" B | dd of=$X/unwritten.bin bs=65536 seek=16 conv=notrunc 2>/dev/null
chown -R 1000:1000 $X
/lab manifest /work/src > /out/src.json
getfattr -R -h -d -m - -e hex --absolute-names $X > /out/src.xattrs 2>/dev/null || true
# Tree for 512-byte blocks: mkfs.xfs 7.3 writes only the first block of a
# multi-block remote symlink (xfs_repair flags it), so drop the 968-byte link.
cp -a /work/src /work/src512
unlink /work/src512/xfs_extra/link_968
/lab manifest /work/src512 > /out/src512.json

cat > /out/variants.txt <<EOF
v5-4k src
v5-1k src -b size=1024
v5-1k-dir8k src -b size=1024 -n size=8192
v5-64k src -b size=65536
v5-classic src -m bigtime=0,metadir=0,rmapbt=0,reflink=0 -i nrext64=0 -n parent=0
v5-isize2k src -i size=2048
v4 src -m crc=0
v4-512-noftype src512 -m crc=0 -b size=512 -i size=256 -n ftype=0
EOF
inspect() { # image path...
  img=$1; shift
  # xfs_db dblock/ablock take filesystem-block offsets; the directory leaf
  # (or node root) block lives at byte offset 32 GiB.
  bs=$(xfs_db -r -c "sb 0" -c "print blocksize" $img | awk "{print \$3}")
  leaf=$((34359738368 / bs))
  for p in "$@"; do
    xfs_db -r -c "path $p" -c "print core.format core.aformat core.nextents core.size" $img 2>&1 | sed "s|^|$p |"
    case $p in */*dir|/many) for b in 0 $leaf; do
      xfs_db -r -c "path $p" -c "dblock $b" -c print $img 2>/dev/null | grep -v core.magic | grep -m1 -i "magic" | sed "s|^|$p dblock$b |" || true; done;;
    esac
    xfs_db -r -c "path $p" -c "ablock 0" -c print $img 2>/dev/null | grep -v core.magic | grep -m1 -i "magic" | sed "s|^|$p ablock0 |" || true
  done
}
while read -r name tree opts; do
  img=/out/$name.img
  truncate -s 0 $img; truncate -s 400M $img
  mkfs.xfs -q -f $opts -p file=/work/$tree $img 2>/dev/null
  case $name in v4|v4-512-noftype|v5-classic)
    f=u3; case $name in v4*) f=u;; esac
    xfs_db -x -c "path /xfs_extra/unwritten.bin" -c "write $f.bmx[0].extentflag 1" $img >/dev/null
    echo "first extent of /xfs_extra/unwritten.bin marked unwritten" > /out/$name.patched;;
  esac
  set +e; xfs_repair -n $img > /work/repair.log 2>&1; rc=$?; set -e
  { echo "rc=$rc"; cat /work/repair.log; } > /out/$name.repair
  mkdir /work/rd-$name
  xfs_db -r -c "rdump / /work/rd-$name" $img 2> /out/$name.rdump.log || true
  /lab manifest /work/rd-$name > /out/$name.rdump.json
  getfattr -R -h -d -m - -e hex --absolute-names /work/rd-$name/xfs_extra > /out/$name.rdump.xattrs 2>/dev/null || true
  inspect $img /many /xfs_extra/bigdir /xfs_extra/blockdir /text /xfs_extra/attr_node.txt \
    /xfs_extra/attr_remote.txt /xattr/tagged.txt /xattr/big_value.txt /xfs_extra/frag.bin \
    /binary/big.bin /xfs_extra/link_500 /links/rel_link > /out/$name.formats
  echo "$name: repair rc=$rc"
done < /out/variants.txt

# Deliberately broken image (mkfs.xfs bug above): 1000-byte remote symlink at 1 KiB.
mkdir -p /work/bad && ln -s "$(head -c 1000 /work/pat)" /work/bad/long
truncate -s 0 /out/bad-symlink-1k.img; truncate -s 400M /out/bad-symlink-1k.img
mkfs.xfs -q -f -b size=1024 -p file=/work/bad /out/bad-symlink-1k.img
set +e; xfs_repair -n /out/bad-symlink-1k.img > /work/repair.log 2>&1; rc=$?; set -e
{ echo "rc=$rc"; cat /work/repair.log; } > /out/bad-symlink-1k.repair
chown "$HUID:$HGID" /out/*
'
