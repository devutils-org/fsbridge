#!/usr/bin/env python3
"""Regenerate the capability matrix at the top of docs/capabilities.md from
`fsbridge --json capabilities`, so the docs cannot drift from the code.
usage: scripts/gen-capabilities-md.py <fsbridge-binary> docs/capabilities.md"""
import json, subprocess, sys

FIELDS = ["detection", "directory_listing", "file_reading", "random_access", "metadata",
          "symlinks", "hard_links", "extended_attributes", "acl", "sparse_files",
          "compression", "encryption", "write"]
caps = json.loads(subprocess.run([sys.argv[1], "--json", "capabilities"],
                                 check=True, capture_output=True).stdout)
out = ["| FS | backend | " + " | ".join(FIELDS) + " |", "|" + "---|" * (len(FIELDS) + 2)]
details, notes = [], []
for c in caps:
    cells = []
    for f in FIELDS:
        v = c.get(f)
        if isinstance(v, dict):
            cells.append(v["status"] + ("*" if v.get("note") else ""))
            if v.get("note"):
                details.append(f"- **{c['filesystem']}** / {f}: {v['note']}")
        else:
            cells.append("full" if v is True else "no" if v is False else str(v))
    out.append(f"| {c['filesystem']} | {c['backend']} | " + " | ".join(cells) + " |")
    notes += [f"- **{c['filesystem']}** : {n}" for n in c.get("notes", [])]
generated = "\n".join(out + ["", "\\* détails :", ""] + details + [""] + notes) + "\n"
path = sys.argv[2]
doc = open(path).read()
marker = "\n## Ce que « validé » veut dire ici"
rest = doc[doc.index(marker):]
open(path, "w").write("<!-- généré par scripts/gen-capabilities-md.py : ne pas éditer à la main -->\n" + generated + rest)
