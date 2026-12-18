#!/usr/bin/env python3
"""Compress test inputs with independent compressors (Python's zlib, Apple's
reference LZVN / LZFSE encoders through decmpfs-codec), inside the
throw-away container of scripts/decmpfs-vectors.sh.

usage: decmpfs-vectors.py <in-dir> <out-dir> <codec> <lzfse-commit>

For every input file <name>: <out>/<name>/whole.<algo> (the whole file in
one stream) and <out>/<name>/chunk-NNNNN.<algo> (each 64 KiB chunk compressed
on its own), algo in zlib, lzvn, lzfse. A missing output means the encoder
refused the input (LZVN cannot encode some incompressible data). A
manifest.json records the tool versions and sizes.
"""
import json
import os
import subprocess
import sys
import zlib

CHUNK = 65536


def main():
    src, out, codec, commit = sys.argv[1:5]
    manifest = {
        "zlib_version": zlib.ZLIB_RUNTIME_VERSION,
        "lzfse_commit": commit,
        "files": {},
    }
    for name in sorted(os.listdir(src)):
        data = open(os.path.join(src, name), "rb").read()
        d = os.path.join(out, name)
        os.makedirs(d, exist_ok=True)
        pieces = [("whole", data)]
        pieces += [("chunk-%05d" % (i // CHUNK), data[i:i + CHUNK]) for i in range(0, len(data), CHUNK)]
        made = {}
        for tag, piece in pieces:
            tmp = os.path.join(d, tag + ".in")
            open(tmp, "wb").write(piece)
            open(os.path.join(d, tag + ".zlib"), "wb").write(zlib.compress(piece, 9))
            made[tag + ".zlib"] = True
            for algo in ("lzvn", "lzfse"):
                dst = os.path.join(d, tag + "." + algo)
                r = subprocess.run([codec, algo + "-encode", tmp, dst])
                if r.returncode == 2:
                    made[tag + "." + algo] = False
                elif r.returncode != 0:
                    raise SystemExit("codec failed on %s/%s" % (name, tag))
                else:
                    made[tag + "." + algo] = True
            os.remove(tmp)
        manifest["files"][name] = {"size": len(data), "outputs": made}
    json.dump(manifest, open(os.path.join(out, "manifest.json"), "w"), indent=1, sort_keys=True)


if __name__ == "__main__":
    main()
