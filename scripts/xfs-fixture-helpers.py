#!/usr/bin/env python3
"""Byte-level edits of disposable XFS fixture images for the fsbridge-xfs lab.

Run inside the throw-away container of scripts/make-xfs-fixtures.sh, on
image files only. Every edited image is then judged by xfsprogs
(xfs_repair -n, xfs_logprint, xfs_db rdump), never by fsbridge-xfs, so
this is an independent (Python, written from the on-disk format
documentation) way to reach on-disk states mkfs.xfs -p cannot produce:

  dirty-log IMG
      Clear the "unmount" flag of the record at the log head and fix the
      record CRC: the log then ends with a record the kernel would replay.
  acl-marker GETFACL_TEXT_FILE A|D TAG
      Print a unique placeholder of the length of the encoded ACL.
  acl IMG MARKER GETFACL_TEXT_FILE
      Replace the unique placeholder value MARKER (an attribute value set
      with `xfs_db attr_set -r SGI_ACL_FILE|SGI_ACL_DEFAULT MARKER`) by the
      xfs_acl on-disk encoding of the ACL in GETFACL_TEXT_FILE (`getfacl -n`
      output, access or default entries according to the marker prefix
      "A" or "D"), and fix the inode CRC (v5).
  extend-symlink IMG INO TARGET_FILE FREE_FSB [split]
      mkfs.xfs 7.3 -p allocates and writes only one block for a symlink
      target needing two. Rewrite the whole target into free blocks
      FREE_FSB, FREE_FSB+1 (one extent) or, with "split", FREE_FSB and
      FREE_FSB+2 (two extents), laid out as the kernel writes it (v5: one
      header + CRC per extent), and point the inode at them. xfs_repair
      then fixes the free-space accounting.
"""
import struct
import sys

BB = 512


def crc32c(data, crc=0xFFFFFFFF):
    for b in data:
        crc ^= b
        for _ in range(8):
            crc = (crc >> 1) ^ (0x82F63B78 if crc & 1 else 0)
    return crc


def crc_field(buf, off):
    """XFS v5 metadata CRC of buf with the 4-byte LE field at off zeroed."""
    b = bytearray(buf)
    b[off:off + 4] = b"\0\0\0\0"
    return struct.pack("<I", crc32c(bytes(b)) ^ 0xFFFFFFFF)


class Img:
    def __init__(self, path):
        self.f = open(path, "r+b")
        sb = self.read(0, 512)
        assert sb[:4] == b"XFSB"
        self.bs = struct.unpack(">I", sb[4:8])[0]
        self.agblocks = struct.unpack(">I", sb[0x54:0x58])[0]
        self.isize = struct.unpack(">H", sb[0x68:0x6A])[0]
        self.inopblog = sb[0x7B]
        self.agblklog = sb[0x7C]
        self.v5 = struct.unpack(">H", sb[0x64:0x66])[0] & 0xF == 5
        incompat = struct.unpack(">I", sb[0xD8:0xDC])[0] if self.v5 else 0
        self.meta_uuid = sb[0xF8:0x108] if incompat & 4 else sb[0x20:0x30]
        self.logstart = struct.unpack(">Q", sb[0x30:0x38])[0]
        self.logblocks = struct.unpack(">I", sb[0x60:0x64])[0]

    def read(self, off, n):
        self.f.seek(off)
        return self.f.read(n)

    def write(self, off, data):
        self.f.seek(off)
        self.f.write(data)

    def lin(self, fsb):
        return (fsb >> self.agblklog) * self.agblocks + (fsb & ((1 << self.agblklog) - 1))

    def inode_off(self, ino):
        agno = ino >> (self.agblklog + self.inopblog)
        agbno = (ino >> self.inopblog) & ((1 << self.agblklog) - 1)
        idx = ino & ((1 << self.inopblog) - 1)
        return (agno * self.agblocks + agbno) * self.bs + idx * self.isize

    def fix_inode_crc(self, off):
        if not self.v5:
            return
        raw = self.read(off, self.isize)
        assert raw[:2] == b"IN" and raw[4] == 3, "not a v3 inode"
        self.write(off + 100, crc_field(raw, 100))


def dirty_log(img):
    base = img.lin(img.logstart) * img.bs
    nbb = img.logblocks * img.bs // BB
    def cyc(bb):
        w = img.read(base + bb * BB, 8)
        return struct.unpack(">I", w[4:8] if w[:4] == b"\xfe\xed\xba\xbe" else w[:4])[0]
    first = cyc(0)
    head = next((bb for bb in range(nbb) if cyc(bb) != first), nbb)
    rhead = next(bb for bb in range(head - 1, -1, -1)
                 if img.read(base + bb * BB, 4) == b"\xfe\xed\xba\xbe")
    hdr = bytearray(img.read(base + rhead * BB, BB))
    h_len, = struct.unpack(">I", hdr[12:16])
    nops, = struct.unpack(">I", hdr[40:44])
    data = bytearray(img.read(base + (rhead + 1) * BB, (h_len + BB - 1) // BB * BB))
    assert nops == 1 and data[9] & 0x20, "head record is not an unmount record"
    data[9] &= ~0x20 & 0xFF
    # xlog_cksum: crc32c over the 324-byte header (h_crc zeroed) then the data.
    h = bytearray(hdr[:324])
    h[32:36] = b"\0\0\0\0"
    crc = crc32c(bytes(data[:h_len]), crc32c(bytes(h)))
    hdr[32:36] = struct.pack("<I", crc ^ 0xFFFFFFFF)
    img.write(base + rhead * BB, bytes(hdr))
    img.write(base + (rhead + 1) * BB, bytes(data))
    print(f"log record at BB {rhead} (head {head}): unmount flag cleared")


TAGS = {"user": (0x01, 0x02), "group": (0x04, 0x08), "mask": (0x10, 0x10), "other": (0x20, 0x20)}


def acl_value(text_file, want_default):
    ents = []
    for line in open(text_file):
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        is_default = line.startswith("default:")
        if is_default != want_default:
            continue
        if is_default:
            line = line[len("default:"):]
        kind, qual, perm = line.split(":")[:3]
        tag = TAGS[kind][1 if qual else 0]
        p = (4 if "r" in perm else 0) | (2 if "w" in perm else 0) | (1 if "x" in perm else 0)
        ents.append(struct.pack(">IIHH", tag, int(qual) if qual else 0xFFFFFFFF, p, 0))
    return struct.pack(">I", len(ents)) + b"".join(ents)


def acl_marker(text_file, kind, tag):
    """Placeholder of the right length: <kind>ACLMARK<tag>###..."""
    n = len(acl_value(text_file, kind == "D"))
    m = f"{kind}ACLMARK{tag}"
    assert len(m) <= n
    return m + "#" * (n - len(m))


def acl(img, marker, text_file):
    value = acl_value(text_file, marker.startswith("D"))
    ents = range((len(value) - 4) // 12)
    assert len(value) == len(marker), f"marker must be {len(value)} bytes long"
    data = open(img.f.name, "rb").read()
    pos = data.find(marker.encode())
    assert pos >= 0 and data.find(marker.encode(), pos + 1) < 0, "marker not unique"
    img.write(pos, value)
    img.fix_inode_crc(pos - pos % img.isize)
    print(f"{marker[0]} ACL with {len(ents)} entries at byte {pos}")


def extend_symlink(img, ino, target_file, free_fsb, split):
    target = open(target_file, "rb").read()
    ioff = img.inode_off(ino)
    raw = bytearray(img.read(ioff, img.isize))
    core = 176 if img.v5 else 100
    assert raw[5] == 2 and struct.unpack(">Q", raw[56:64])[0] == len(target)
    hdr = 56 if img.v5 else 0
    nblocks = (len(target) + img.bs - hdr - 1) // (img.bs - hdr)
    assert nblocks == 2, nblocks
    # Like the kernel (xfs_symlink_write_target): one buffer per extent,
    # with (v5) one header at its start and a CRC over the whole extent.
    exts = [(0, free_fsb, 1), (1, free_fsb + 2, 1)] if split else [(0, free_fsb, 2)]
    done = 0
    recs = b""
    for off, fsb, n in exts:
        lin = img.lin(fsb)
        buf = bytearray(n * img.bs)
        chunk = target[done:done + n * img.bs - hdr]
        if img.v5:
            struct.pack_into(">III", buf, 0, 0x58534C4D, done, len(chunk))
            buf[16:32] = img.meta_uuid
            struct.pack_into(">QQQ", buf, 32, ino, lin * (img.bs // BB), 0)
        buf[hdr:hdr + len(chunk)] = chunk
        if img.v5:
            buf[12:16] = crc_field(buf, 12)
        img.write(lin * img.bs, bytes(buf))
        done += len(chunk)
        recs += struct.pack(">QQ", (off << 9) | (fsb >> 43),
                            ((fsb & ((1 << 43) - 1)) << 21) | n)
    assert done == len(target)
    raw[core:core + len(recs)] = recs
    struct.pack_into(">Q", raw, 64, nblocks)  # di_nblocks
    if img.v5 and struct.unpack(">Q", raw[120:128])[0] & (1 << 4):  # nrext64
        struct.pack_into(">Q", raw, 24, len(exts))
    else:
        struct.pack_into(">I", raw, 76, len(exts))
    img.write(ioff, bytes(raw))
    img.fix_inode_crc(ioff)
    print(f"inode {ino}: {len(target)}-byte target in {len(exts)} extent(s) at fsb {free_fsb}")


def main():
    cmd, path, *args = sys.argv[1:]
    if cmd == "acl-marker":
        print(acl_marker(path, args[0], args[1]))
        return
    img = Img(path)
    if cmd == "dirty-log":
        dirty_log(img)
    elif cmd == "acl":
        acl(img, args[0], args[1])
    elif cmd == "extend-symlink":
        extend_symlink(img, int(args[0]), args[1], int(args[2]), args[3:] == ["split"])
    else:
        sys.exit(f"unknown command {cmd}")
    img.f.close()


if __name__ == "__main__":
    main()
