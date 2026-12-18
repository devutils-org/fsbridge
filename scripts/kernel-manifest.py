#!/usr/bin/env python3
"""Print, as JSON, every entry under a mounted directory in the shape of the
`fs-manifest` example (kind, size, mode, mtime_ns, sha256, link_target), so a
real volume read by FSBridge can be compared with the kernel driver's view.

Usage: kernel-manifest.py MOUNTPOINT > theirs.json
Errors are recorded per entry; the walk never follows symlinks.
"""
import hashlib
import json
import os
import stat
import sys


def main():
    root = sys.argv[1]
    out = {}
    files = errors = 0
    stack = [""]
    while stack:
        rel = stack.pop()
        full = os.path.join(root, rel) if rel else root
        try:
            names = os.listdir(full)
        except OSError as e:
            errors += 1
            out[rel] = {"error": str(e)}
            continue
        for name in names:
            p = f"{rel}/{name}" if rel else name
            fp = os.path.join(full, name)
            try:
                st = os.lstat(fp)
            except OSError as e:
                errors += 1
                out[p] = {"error": str(e)}
                continue
            m = st.st_mode
            kind = ("file" if stat.S_ISREG(m) else "dir" if stat.S_ISDIR(m)
                    else "symlink" if stat.S_ISLNK(m) else "special")
            ent = {"kind": kind, "size": st.st_size, "mode": m & 0o7777,
                   "mtime_ns": st.st_mtime_ns}
            if kind == "file":
                h = hashlib.sha256()
                try:
                    with open(fp, "rb") as f:
                        while True:
                            b = f.read(1 << 20)
                            if not b:
                                break
                            h.update(b)
                    ent["sha256"] = h.hexdigest()
                except OSError as e:
                    errors += 1
                    ent["error"] = str(e)
                files += 1
                if files % 20000 == 0:
                    print(f"{files} files", file=sys.stderr)
            elif kind == "symlink":
                ent["link_target"] = os.fsdecode(os.readlink(fp))
            elif kind == "dir":
                stack.append(p)
            out[p] = ent
    print(f"done: {files} files, {errors} errors", file=sys.stderr)
    json.dump(out, sys.stdout)


if __name__ == "__main__":
    main()
