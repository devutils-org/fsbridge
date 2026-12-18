#!/usr/bin/env bash
# Build disposable XFS images with a realtime section for the fsbridge-xfs
# realtime lab, and record what the Linux kernel XFS driver reads from them.
#
# mkfs.xfs cannot populate realtime files ("creating realtime files from
# proto file not supported"), so the files are written by the real kernel
# driver: a throw-away QEMU/KVM guest (Alpine linux-virt kernel, XFS_RT=y)
# runs inside an unprivileged Alpine container, attaches the disposable
# image files as virtio disks, mounts them with -o rtdev=, writes the test
# tree (chattr +r files and an rtinherit directory), unmounts, remounts
# read-only and records the manifest the kernel sees. Nothing touches the
# host kernel or a host disk: the guest kernel and its modules live in the
# container, the only device given to Docker is /dev/kvm (falls back to
# TCG emulation when it is absent).
#
# usage: scripts/make-xfs-rt-fixtures.sh <dataset-dir> <out-dir> <static-fsbridge-lab>
#
# Outputs in <out-dir>, per variant listed in variants.txt
# ("<name> <rt: ext|int> <mkfs options>"):
#   <v>.img / <v>.rt.img   data and realtime images (sparse); no .rt.img for
#                          an internal realtime section (rt: int)
#   <v>.kernel.json        manifest (fsbridge-lab format) of the read-only
#                          kernel mount (oracle 1)
#   <v>.rdump.json         manifest of `xfs_db -R <rt> rdump` (libxfs, oracle 2)
#   <v>.rtflags            "<0|1> <path>" per regular file: the kernel's
#                          FS_XFLAG_REALTIME (xfs_io stat), to prove which
#                          files really live on the realtime device
#   <v>.sb                 xfs_db view of the realtime superblock fields
#   <v>.formats            xfs_db view of the data fork format of a few files
#                          (cases/frag must be a BMBT: format 3 = btree)
#   <v>.repair             `xfs_repair -n` output; first line "rc=N"
#   <v>.guest.log          guest console
set -euo pipefail
SRC=$(realpath "${1:?dataset dir}")
OUT=$(realpath -m "${2:?out dir}")
LAB=$(realpath "${3:?static fsbridge-lab binary}")
mkdir -p "$OUT"
KVM=()
[ -r /dev/kvm ] && [ -w /dev/kvm ] && KVM=(--device /dev/kvm)
docker run --rm --cap-add SYS_ADMIN "${KVM[@]}" --tmpfs /work:exec,size=6g \
  -e TZ=UTC -e HUID="$(id -u)" -e HGID="$(id -g)" \
  -v "$SRC":/src:ro -v "$OUT":/out -v "$LAB":/lab:ro alpine:latest sh -euc '
apk add -q xfsprogs xfsprogs-extra linux-virt qemu-system-x86_64 busybox-static \
  attr coreutils kmod cpio >/dev/null 2>&1
KV=$(ls /lib/modules)
ACCEL="-accel tcg"; [ -c /dev/kvm ] && ACCEL="-enable-kvm"
# --- guest initramfs: busybox, the kernel modules XFS needs, xfs_io/cp/setfattr
R=/work/initrd; mkdir -p $R/bin $R/mods $R/dev $R/proc $R/sys $R/mnt $R/tmp $R/out
cp /bin/busybox.static $R/bin/busybox
for m in virtio_blk xfs; do modprobe -S $KV --show-depends $m; done \
  | awk "\$1==\"insmod\"{print \$2}" | awk "!s[\$0]++" > /work/mods.txt
n=0
while read -r p; do
  n=$((n+1)); b=$(printf %02d $n).ko
  case $p in *.gz) zcat $p > $R/mods/$b;; *) cp $p $R/mods/$b;; esac
  echo $b >> $R/mods/order
done < /work/mods.txt
for t in xfs_io setfattr coreutils; do
  p=$(command -v $t || echo /bin/$t); cp $p $R/bin/
  for l in $(ldd $p | awk "/=>/{print \$3} /ld-musl/{print \$1}"); do
    if [ -f "$l" ]; then mkdir -p $R$(dirname $l); cp $l $R$l; fi
  done
done
cp /lab $R/bin/lab
cp -a /src $R/src
cat > $R/init <<"IN"
#!/bin/busybox sh
/bin/busybox --install -s /bin
export PATH=/bin
ln -sf coreutils /bin/cp
mount -t proc p /proc; mount -t sysfs s /sys; mount -t devtmpfs d /dev
for m in $(cat /mods/order); do insmod /mods/$m; done
sleep 1
. /job.sh
sync
poweroff -f
IN
chmod +x $R/init
cat > $R/job.sh <<"JOB"
set -u
RTOPT=""; [ -b /dev/vdc ] && RTOPT=",rtdev=/dev/vdc"
mount -t xfs -o rw$RTOPT /dev/vdb /mnt || { echo "GUEST: mount failed"; exit 1; }
RTX=$(cat /rtx)
cd /mnt
# Plain copy on the data device, and the same tree under an rtinherit
# directory: every regular file created below it goes to the realtime device.
mkdir data rt
cp -a /src/. data/
xfs_io -c "chattr +t" rt
cp -a /src/. rt/
mkdir cases
c=cases
x() { xfs_io -f -c "chattr +r" "$@"; }
x -c "pwrite -q -S 0x61 0 5000" $c/small
x -c "pwrite -q -S 0x62 0 $((RTX * 3))" $c/aligned_3rtx
x -c "pwrite -q -S 0x63 0 $((RTX + 1))" $c/one_rtx_plus_1
x -c "pwrite -q -S 0x64 0 4096" -c "pwrite -q -S 0x65 3m 10000" -c "truncate 20m" $c/sparse
x -c "falloc 0 2m" -c "pwrite -q -S 0x66 512k 70000" $c/unwritten
x -c "falloc -k 0 1m" -c "pwrite -q -S 0x67 0 3000" $c/prealloc_past_eof
x $c/empty
x -c "pwrite -q -S 0x68 0 9000" $c/xattr
setfattr -n user.rt -v on-the-data-device $c/xattr
ln $c/small $c/small_hardlink
head -c 41943040 /dev/urandom > /tmp/big
x -c "pwrite -q -i /tmp/big 0 41943040" $c/big_40m
xfs_io -d -f -c "chattr +r" -c "pwrite -q -b 1m 0 4m" $c/direct_io
# Many islands: one rt extent each, enough extents for a BMBT data fork.
i=0; cmd=""
while [ $i -lt 300 ]; do cmd="$cmd -c \"pwrite -q -S $((i % 250 + 1)) $((i * 2 * RTX)) 1000\""; i=$((i+1)); done
eval xfs_io -f -c \"chattr +r\" $cmd $c/frag
xfs_io -f -c "pwrite -q -S 0x69 0 7000" $c/not_rt
cd /
umount /mnt
mount -t xfs -o ro$RTOPT /dev/vdb /mnt || { echo "GUEST: ro mount failed"; exit 1; }
lab manifest /mnt > /out/kernel.json
find /mnt -type f | while IFS= read -r f; do
  if xfs_io -r -c stat "$f" | grep -q "xflags = .*\[r"; then r=1; else r=0; fi
  echo "$r ${f#/mnt/}"
done | sort -k2 > /out/rtflags
xfs_io -r -c "bmap -v" /mnt/cases/frag | tail -n +3 | wc -l > /out/frag.extents
umount /mnt
cd /out && tar -cf /dev/vda kernel.json rtflags frag.extents
echo "GUEST: done"
JOB

cd /work
cat > /out/variants.txt <<EOF
rt-x1 ext -m metadir=0 -r extsize=4k
rt-x4 ext -m metadir=0 -r extsize=16k
rt-x5-1k ext -m metadir=0 -b size=1024 -r extsize=5k
rt-x256 ext -m metadir=0 -r extsize=1m
rt-v4-x2 ext -m crc=0 -r extsize=8k
rtg-x1 ext -r rgsize=8m
rtg-x5 ext -r extsize=20k,rgsize=8000k
zoned ext -r zoned=1,rgsize=64m
zoned-int int -r zoned=1
EOF
while read -r name kind opts; do
  img=/out/$name.img; rt=/out/$name.rt.img
  rm -f $img $rt
  if [ $kind = ext ]; then truncate -s 320M $img; else truncate -s 4G $img; fi
  rtsize=768M; case $name in zoned*) rtsize=2G;; esac
  rtarg=""; drives=""
  if [ $kind = ext ]; then
    truncate -s $rtsize $rt; rtarg="-r rtdev=$rt"
    drives="-drive file=$rt,format=raw,if=virtio"
  fi
  # shellcheck disable=SC2086
  mkfs.xfs -q -f $opts $rtarg $img 2>/dev/null
  dbrt=""; [ $kind = ext ] && dbrt="-R $rt"
  for f in versionnum blocksize rextsize rblocks rextents rgcount rgextents rgblklog rtstart features_incompat; do
    xfs_db -r $dbrt -c "sb 0" -c "print $f" $img 2>/dev/null || true
  done > /out/$name.sb
  bs=$(awk "/^blocksize/{print \$3}" /out/$name.sb)
  rx=$(awk "/^rextsize/{print \$3}" /out/$name.sb)
  echo $((bs * rx)) > $R/rtx
  (cd $R && find . | cpio -o -H newc 2>/dev/null | gzip -1) > /work/initrd.gz
  rm -f /work/res.tar; truncate -s 64M /work/res.tar
  qemu-system-x86_64 $ACCEL -m 1536 -nographic -no-reboot -kernel /boot/vmlinuz-virt \
    -initrd /work/initrd.gz -append "console=ttyS0 quiet panic=-1" \
    -drive file=/work/res.tar,format=raw,if=virtio \
    -drive file=$img,format=raw,if=virtio $drives < /dev/null > /out/$name.guest.log 2>&1
  grep -q "GUEST: done" /out/$name.guest.log || { echo "$name: guest failed"; tail -30 /out/$name.guest.log; exit 1; }
  mkdir -p /work/res-$name; tar -xf /work/res.tar -C /work/res-$name
  cp /work/res-$name/kernel.json /out/$name.kernel.json
  cp /work/res-$name/rtflags /out/$name.rtflags
  set +e; xfs_repair -n $( [ $kind = ext ] && echo "-r $rt" ) $img > /work/repair.log 2>&1; rc=$?; set -e
  { echo "rc=$rc"; cat /work/repair.log; } > /out/$name.repair
  mkdir /work/rd-$name
  xfs_db -r $dbrt -c "rdump / /work/rd-$name" $img 2> /out/$name.rdump.log || true
  /lab manifest /work/rd-$name > /out/$name.rdump.json
  for p in /cases/frag /cases/big_40m /cases/not_rt; do
    xfs_db -r $dbrt -c "path $p" -c "print core.format core.realtime core.nextents" $img | sed "s|^|$p |"
  done > /out/$name.formats
  echo "$name: rtx=$(cat $R/rtx) repair rc=$rc rt files=$(grep -c "^1 " /out/$name.rtflags) data files=$(grep -c "^0 " /out/$name.rtflags) frag extents=$(cat /work/res-$name/frag.extents)"
done < /out/variants.txt
chown "$HUID:$HGID" /out/*
'
