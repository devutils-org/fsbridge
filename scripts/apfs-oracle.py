#!/usr/bin/env python3
"""Independent APFS oracle: walk volume 0 of an APFS container with
libfsapfs (pyfsapfs, by Joachim Metz, the reference used by dfvfs) and print
a JSON manifest on stdout.

Run inside a throw-away container (see scripts/apfs-oracle.sh); never on the
host. usage: apfs-oracle.py <image> [<byte offset> [<expected version>]]
The libfsapfs version is recorded in the output ("libfsapfs_version") and,
when an expected version is given, must match it.
"""
import hashlib
import json
import sys

import pyfsapfs

KINDS = {0o040000: "dir", 0o100000: "file", 0o120000: "symlink"}


def main():
    path = sys.argv[1]
    offset = int(sys.argv[2]) if len(sys.argv) > 2 else 0
    version = pyfsapfs.get_version()
    if len(sys.argv) > 3 and version != sys.argv[3]:
        raise SystemExit("libfsapfs %s installed, %s expected" % (version, sys.argv[3]))
    f = open(path, "rb")
    f.seek(offset)

    class Sub:
        """File-like view starting at `offset`."""

        def read(self, n=-1):
            return f.read(n)

        def seek(self, o, whence=0):
            if whence == 0:
                return f.seek(offset + o) - offset
            return f.seek(o, whence) - offset

        def tell(self):
            return f.tell() - offset

        def get_size(self):
            return f.seek(0, 2) - offset

    c = pyfsapfs.container()
    c.open_file_object(Sub())
    out = {"volumes": c.number_of_volumes, "entries": {}, "libfsapfs_version": version}
    v = c.get_volume(0)
    out["volume_name"] = v.name
    out["volume_identifier"] = v.identifier
    if v.is_locked():
        out["locked"] = True
        print(json.dumps(out, indent=1, sort_keys=True))
        return
    stack = [("", v.get_root_directory())]
    while stack:
        prefix, d = stack.pop()
        for i in range(d.number_of_sub_file_entries):
            e = d.get_sub_file_entry(i)
            p = prefix + "/" + e.name if prefix else e.name
            mode = e.file_mode
            kind = KINDS.get(mode & 0o170000, "special")
            ent = {
                "identifier": e.identifier,
                "parent_identifier": e.parent_identifier,
                "kind": kind,
                "mode": mode & 0o7777,
                "uid": e.owner_identifier,
                "gid": e.group_identifier,
                "nlink": e.number_of_links,
                "size": e.size,
                "mtime_ns": e.get_modification_time_as_integer(),
                "atime_ns": e.get_access_time_as_integer(),
                "ctime_ns": e.get_inode_change_time_as_integer(),
                "btime_ns": e.get_creation_time_as_integer(),
                "xattrs": {},
            }
            for k in range(e.number_of_extended_attributes):
                x = e.get_extended_attribute(k)
                x.seek_offset(0, 0)
                ent["xattrs"][x.name] = x.read_buffer(x.size).hex()
            if kind == "file":
                h = hashlib.sha256()
                e.seek_offset(0, 0)
                left = e.size
                while left > 0:
                    b = e.read_buffer(min(left, 1 << 20))
                    if not b:
                        raise SystemExit("short read on " + p)
                    h.update(b)
                    left -= len(b)
                ent["sha256"] = h.hexdigest()
            if kind == "symlink":
                ent["link_target"] = e.symbolic_link_target
            out["entries"][p] = ent
            if kind == "dir":
                stack.append((p, e))
    print(json.dumps(out, indent=1, sort_keys=True))


if __name__ == "__main__":
    main()
