#!/usr/bin/env python3
"""Summarize raw.jsonl: median wall time (incl. sync), throughput, peak RSS."""
import json, os, statistics, sys
from collections import defaultdict

out, src = sys.argv[1], sys.argv[2]

def du(p):
    t = 0
    for d, _, fs in os.walk(p):
        for f in fs:
            t += os.lstat(os.path.join(d, f)).st_size
    return t

size = {"large": du(os.path.join(src, "large")), "small": du(os.path.join(src, "small"))}
size["image"] = size["large"] + size["small"]
rows = defaultdict(list)
order = []
for line in open(os.path.join(out, "raw.jsonl")):
    r = json.loads(line)
    k = (r["scenario"], r["tool"])
    if k not in rows:
        order.append(k)
    rows[k].append(r["m"])
print(f"# Benchmark summary ({os.path.basename(out)})\n")
print(open(os.path.join(out, "env.txt")).read().replace("\n", "  \n"))
print("Wall time includes `sync -f` of the destination; source page cache evicted before each run.\n")
print("| scenario | tool | runs | median wall (s) | min-max (s) | throughput (MiB/s) | user+sys (s) | peak RSS (MiB) | exit codes |")
print("|---|---|---|---|---|---|---|---|---|")
for k in order:
    ms = rows[k]
    w = [m["wall_s"] for m in ms]
    med = statistics.median(w)
    cpu = statistics.median([m["user_s"] + m["sys_s"] for m in ms])
    rss = max(m["max_rss_kib"] for m in ms) / 1024
    ex = sorted({m["exit"] for m in ms})
    print(f"| {k[0]} | {k[1]} | {len(ms)} | {med:.2f} | {min(w):.2f}-{max(w):.2f} | {size[k[0]] / med / 2**20:.0f} | {cpu:.2f} | {rss:.0f} | {ex} |")
print(f"\nData: large = {size['large'] / 2**30:.2f} GiB, small = {size['small'] / 2**20:.1f} MiB in files of 4 KiB; image = both sets in one ext4 image.")
