# HFS+ test fixtures

Images are stored in a compact form (`*.sparse`: zero sectors omitted,
format in `tests/common/mod.rs`, written by
`cargo run -p fsbridge-hfsplus --example hfsplus-sparsify -- <img> <out>`).
Every oracle file was produced by an implementation independent of this
crate, inside a throw-away Alpine container, by
`scripts/make-hfsplus-fixtures.sh`.

| Image | Written by | Oracles |
|---|---|---|
| `dfvfs-hfsplus.raw` | macOS (dfvfs test data) | hfsfuse manifest, TSK listing, dfvfs test expectations |
| `dfvfs-apm.dmg` | macOS, HFS+ inside an Apple Partition Map (dfvfs test data) | hfsfuse manifest, TSK listing |
| `xorriso-mini.iso` | libisofs (`xorriso -as mkisofs -hfsplus`), hybrid ISO with APM | hfsfuse manifest, TSK listing (partial: TSK skips sub-trees of libisofs catalogs) |
| `mkfs-plain.img` | hfsprogs `mkfs.hfsplus` | TSK listing, `fsck.hfsplus -n` |
| `mkfs-jnl.img` | hfsprogs `mkfs.hfsplus -J` (journaled) | TSK listing, `fsck.hfsplus -n` |
| `mkfs-hfsx.img` | hfsprogs `mkfs.hfsplus -s -J` (HFSX, case-sensitive) | TSK listing, `fsck.hfsplus -n` |
| `dfvfs-crafted` (built in memory) | `dfvfs-hfsplus.raw` edited by `tests/common/craft.rs` | hfsfuse manifest, `fsck.hfsplus -n` |

* `*.oracle.json`: `fsbridge-lab manifest` of the volume mounted with
  hfsfuse (read-only FUSE driver, NetBSD libhfs based) — content hashes,
  sizes, types, modes, owners, mtimes, symlink targets, `user.*` xattrs
  (hfsfuse's synthetic `user.hfsfuse.*` attributes are ignored by the tests).
  hfsfuse hangs on the empty volumes written by `mkfs.hfsplus`, so those are
  checked with TSK only.
* `*.tsk.txt`: The Sleuth Kit `fsstat` + `fls -a -r -p` output (paths,
  types, CNIDs, volume name, case sensitivity).
* `*.fsck.txt`: `fsck.hfsplus -n -f` (hfsprogs). The HFSX volume is reported
  for a missing HasFolderCount flag on its root by hfsprogs' own fsck; the
  crafted volume is reported for hard-link bookkeeping fields (link-chain
  counts and dates) only — its B-trees pass.

`xorriso-mini.iso` was built from a small hand-made tree: text files
(40 000 random bytes, a pre-1970 mtime), NFC/NFD/CJK/emoji/Greek names, a
name containing `:`, relative/absolute/dangling/directory symlinks, modes
755/600/4755/444/2775 and a sticky directory, a FIFO, 8 nested directories,
`case/Readme` and 500 empty files (`empties/e001`..`e500`, enough for a
two-level catalog B-tree). If `tests/common/craft.rs` changes,
`dfvfs-crafted.*` must be regenerated (the `hfsplus-craft` example writes
the image; pass its directory as `<extra-dir>` to the fixture script).

## Third-party data

`dfvfs-hfsplus.raw.sparse` and `dfvfs-apm.dmg.sparse` are
`test_data/hfsplus.raw` (sha256 `03cfaa73…b08`) and `test_data/apm.dmg`
(sha256 `897f487f…18ff`) from https://github.com/log2timeline/dfvfs,
Copyright the dfVFS authors, licensed under the Apache License 2.0
(https://www.apache.org/licenses/LICENSE-2.0). They are stored re-encoded
(zero sectors omitted), byte-for-byte identical once decoded.
