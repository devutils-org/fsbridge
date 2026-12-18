#!/usr/bin/env python3
"""Independent readers of decmpfs-compressed files, for FSBridge's tests.

usage: decmpfs-oracle.py libfsapfs <image> <expected version>
       decmpfs-oracle.py libfshfs  <image> <expected version>
       decmpfs-oracle.py mounted   <directory>

Walks the volume (libfsapfs / libfshfs Python bindings, or a directory
mounted by hfsfuse) and prints JSON: {"version": ..., "entries": {path:
{"kind", "size", "sha256" | "error", "xattrs": [names]}}}. A read error is
recorded per file instead of aborting, so one unsupported file does not hide
the others. Runs in a throw-away container (scripts/decmpfs-oracle.sh).
"""
import hashlib
import json
import os
import stat
import sys


def digest(read, size):
    h = hashlib.sha256()
    left = size
    while left > 0:
        b = read(min(left, 1 << 20))
        if not b:
            raise IOError("short read")
        h.update(b)
        left -= len(b)
    return h.hexdigest()


def walk_lib(mod, path):
    f = open(path, "rb")
    if mod.__name__ == "pyfsapfs":
        c = mod.container()
        c.open_file_object(f)
        v = c.get_volume(0)
    else:
        v = mod.volume()
        v.open_file_object(f)
    out = {}
    stack = [("", v.get_root_directory())]
    while stack:
        prefix, d = stack.pop()
        for i in range(d.number_of_sub_file_entries):
            e = d.get_sub_file_entry(i)
            p = prefix + "/" + e.name if prefix else e.name
            mode = e.file_mode
            kind = {0o040000: "dir", 0o100000: "file", 0o120000: "symlink"}.get(mode & 0o170000, "special")
            ent = {"kind": kind, "xattrs": []}
            try:
                for k in range(e.number_of_extended_attributes):
                    ent["xattrs"].append(e.get_extended_attribute(k).name)
            except Exception as x:  # noqa: BLE001
                ent["xattrs_error"] = str(x)
            if kind == "file":
                try:
                    ent["size"] = e.size
                    e.seek_offset(0, 0)
                    ent["sha256"] = digest(e.read_buffer, e.size)
                except Exception as x:  # noqa: BLE001
                    ent["error"] = str(x).splitlines()[0] if str(x) else repr(x)
            out[p] = ent
            if kind == "dir":
                stack.append((p, e))
    return out


def walk_dir(root):
    out = {}
    for dirpath, dirs, files in os.walk(root):
        for n in dirs + files:
            full = os.path.join(dirpath, n)
            p = os.path.relpath(full, root)
            st = os.lstat(full)
            kind = "dir" if stat.S_ISDIR(st.st_mode) else "file" if stat.S_ISREG(st.st_mode) else "other"
            ent = {"kind": kind}
            try:
                ent["xattrs"] = sorted(os.listxattr(full, follow_symlinks=False))
            except OSError as x:
                ent["xattrs_error"] = str(x)
            if kind == "file":
                ent["size"] = st.st_size
                try:
                    with open(full, "rb") as fh:
                        ent["sha256"] = digest(fh.read, st.st_size)
                except OSError as x:
                    ent["error"] = str(x)
            out[p] = ent
    return out


def main():
    what = sys.argv[1]
    if what == "mounted":
        print(json.dumps({"entries": walk_dir(sys.argv[2])}, indent=1, sort_keys=True))
        return
    mod = __import__("pyfsapfs" if what == "libfsapfs" else "pyfshfs")
    version = mod.get_version()
    if version != sys.argv[3]:
        raise SystemExit("%s %s installed, %s expected" % (what, version, sys.argv[3]))
    print(json.dumps({"version": version, "entries": walk_lib(mod, sys.argv[2])}, indent=1, sort_keys=True))


if __name__ == "__main__":
    main()
