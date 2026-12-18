<!-- généré par scripts/gen-capabilities-md.py : ne pas éditer à la main -->
| FS | backend | detection | directory_listing | file_reading | random_access | metadata | symlinks | hard_links | extended_attributes | acl | sparse_files | compression | encryption | write |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| ext2/ext3/ext4 | fsbridge-ext4 (pure Rust) | full | partial* | full | full | full | full | full | full | partial* | full | not_applicable | partial* | no |
| fat12/16/32 | fsbridge-fat (pure Rust) | full | full | full | full | partial* | not_applicable | not_applicable | not_applicable | not_applicable | not_applicable | not_applicable | not_applicable | no |
| exfat | fsbridge-fat (pure Rust) | full | full | full | full | partial* | not_applicable | not_applicable | not_applicable | not_applicable | partial* | not_applicable | not_applicable | no |
| ntfs | fsbridge-ntfs (pure Rust, `ntfs` crate) | full | full | partial* | full | partial* | partial* | full | partial* | no | full | partial* | no | no |
| apfs | fsbridge-apfs (pure Rust, read-only) | full | full | partial* | full | partial* | full | full | partial* | no | partial* | partial* | no | no |
| hfsplus | fsbridge-hfsplus (pure Rust) | full | full | partial* | full | partial* | full | partial* | partial* | no | not_applicable | partial* | not_applicable | no |
| btrfs | fsbridge-btrfs (pure Rust) | full | full | partial* | full | full | full | full | full | partial* | full | full | not_applicable | no |
| xfs | fsbridge-xfs (pure Rust) | full | partial* | partial* | full | full | full | full | partial* | partial* | full | not_applicable | not_applicable | no |
| zfs | none | full | no | no | no | no | no | no | no | no | no | no | no | no |
| refs | none | full | no | no | no | no | no | no | no | no | no | no | no | no |

\* détails :

- **ext2/ext3/ext4** / directory_listing: linear and htree read linearly; casefold lookups are exact-match
- **ext2/ext3/ext4** / acl: POSIX ACLs exposed as system.posix_acl_* xattrs (Linux VFS format); richacl raw
- **ext2/ext3/ext4** / encryption: fscrypt detected, encrypted inodes refused
- **fat12/16/32** / metadata: timestamps are local time without zone (read as UTC unless a UTC offset is given); DOS attributes
- **exfat** / metadata: 10 ms timestamps with UTC offset when recorded; DOS attributes
- **exfat** / sparse_files: bytes beyond ValidDataLength read as zeros
- **ntfs** / file_reading: EFS-encrypted files and reparse points whose $DATA is not the content (dedup, cloud placeholders, WOF/CompactOS compression) are refused
- **ntfs** / metadata: timestamps (100 ns) and Windows attributes; no POSIX mode/owner, no ACL (security descriptors not translated)
- **ntfs** / symlinks: symlink, junction and WSL reparse points; absolute Windows targets are returned verbatim
- **ntfs** / extended_attributes: named data streams exposed as user.* (ntfs-3g mapping); $EA not read
- **ntfs** / compression: LZNT1 (compressed attribute, 16-cluster units, clusters up to 4 KiB) is decompressed; WOF/CompactOS (XPRESS/LZX) files are refused
- **apfs** / file_reading: dataless (cloud-evicted) files and decmpfs types 5, 13/14 (LZBITMAP) and unknown are refused; volume 0 by default
- **apfs** / metadata: POSIX mode, owner, ns timestamps (incl. birth time); BSD flags and Finder info not exposed
- **apfs** / extended_attributes: exposed as user.<name>; com.apple.fs.* (symlink target) hidden, and com.apple.decmpfs / com.apple.ResourceFork of compressed files hidden (as macOS)
- **apfs** / sparse_files: holes read as zeros and reported as data ranges; not validated on a real sparse fixture
- **apfs** / compression: decmpfs decompressed transparently: types 1, 3/4 (zlib), 7/8 (LZVN), 9/10 (stored, 0xCC marker), 11/12 (LZFSE); types 5 (sparse), 13/14 (LZBITMAP) and unknown types refused; validated on synthetic images only (no macOS-written compressed fixture)
- **hfsplus** / file_reading: decmpfs types 5, 13/14 (LZBITMAP) and unknown, compressed files with a non-empty data fork and compressed symlinks are refused
- **hfsplus** / metadata: BSD mode/owner when recorded (absent on volumes written by classic Mac OS); 1 s timestamps; BSD flags not exposed
- **hfsplus** / hard_links: file (iNode) and directory (dir_) hard links resolved per TN1150; each path through a directory hard link is a separate directory node (file id = target folder), so a copy duplicates its content (Time Machine backups grow accordingly) and a link to its own ancestor is reported as a cycle; validated with hfsfuse on an edited volume only, not on hard links written by macOS
- **hfsplus** / extended_attributes: attributes B-tree (inline and fork data, "user." prefix added unless already present and unambiguous), Finder info and resource fork exposed as user.* xattrs; at most 64 MiB per value and 128 MiB per file; values sharing blocks refused as corrupt; fork-data attributes validated on an edited volume only
- **hfsplus** / compression: decmpfs decompressed transparently: types 1, 3/4 (zlib), 7/8 (LZVN), 9/10 (stored, 0xCC marker), 11/12 (LZFSE); types 5 (sparse), 13/14 (LZBITMAP) and unknown types refused; validated on crafted volumes only (no macOS-written compressed fixture)
- **btrfs** / file_reading: SINGLE, DUP, RAID1/1C3/1C4, RAID0, RAID10 (multi-device: every member given, or degraded while a complete copy remains); RAID5/6 refused
- **btrfs** / acl: POSIX ACLs exposed as system.posix_acl_* xattrs (stored by btrfs in the Linux VFS format)
- **xfs** / directory_listing: all directory formats listed from their data blocks; lookups are linear and exact-match (ascii-ci volumes are not folded)
- **xfs** / file_reading: files on an external realtime device need its image too (classic, rtgroups and zoned formats); without it they are refused with an explicit error
- **xfs** / extended_attributes: user/trusted/security namespaces; parent pointers hidden
- **xfs** / acl: POSIX ACLs exposed as system.posix_acl_* xattrs (Linux VFS format)

- **ext2/ext3/ext4** : journal is never replayed (read-only)
- **ext2/ext3/ext4** : crc32c checksums verified for superblock, inodes, extent, directory and xattr blocks
- **fat12/16/32** : 8.3-only names with OEM bytes >= 0x80 are decoded as code page 437
- **fat12/16/32** : case-insensitive lookup: long names up-cased with the exFAT recommended up-case table (1:1 UTF-16 mapping, no ß/SS or Turkish i rules); 8.3 aliases also match
- **fat12/16/32** : names ending with dots or spaces are listed as recorded and resolve by their exact name; otherwise trailing dots of a looked-up name are ignored, as Linux does
- **exfat** : entry-set checksums are verified
- **exfat** : case-insensitive lookup with the volume's up-case table (TableChecksum, mandatory mappings and coverage validated; NameHash verified on lookup)
- **exfat** : names ending with dots or spaces are listed as recorded and resolve by their exact name; otherwise trailing dots of a looked-up name are ignored, as Linux does
- **ntfs** : $LogFile is never replayed; a dirty volume is reported
- **ntfs** : valid data length is honoured (bytes past it read as zeros)
- **ntfs** : MFT metafiles ($MFT, $Extend, ...) are hidden
- **ntfs** : path lookup is case-insensitive ($UpCase of the volume, exact match preferred); DOS 8.3 aliases are not resolved
- **apfs** : encrypted volumes, sealed system volumes and Fusion containers are refused
- **apfs** : snapshots are ignored: the live file system is read
- **apfs** : name lookup is exact (no case/normalization folding)
- **apfs** : Fletcher-64 checksums of every metadata object are verified
- **hfsplus** : journal never replayed (warning when it holds transactions)
- **hfsplus** : decmpfs (transparent compression) decoded; com.apple.decmpfs and the resource fork of a compressed file are hidden from the extended attributes, as on macOS
- **hfsplus** : ACLs (com.apple.system.Security) only as a raw xattr, not translated
- **hfsplus** : HFS standard volumes refused; HFS+ in an HFS wrapper or an Apple Partition Map is found
- **hfsplus** : device numbers decoded with the macOS dev_t layout (8-bit major)
- **hfsplus** : names stored with ':' or U+2400 next to a '/' or NUL twin (crafted or foreign volumes only) make that folder's listing fail (Unsupported)
- **btrfs** : superblock, tree block and file data checksums verified (crc32c, xxhash64, sha256, blake2b); DUP/RAID1/RAID10 copies used as fallback (sector by sector for file data)
- **btrfs** : multi-device volumes: members matched by fsid/devid/device uuid; stale members (older generation) left out; a missing member is accepted only if every chunk keeps a complete copy (reported as degraded)
- **btrfs** : file data of inodes without NODATASUM must have checksums: a sector missing from the checksum tree is refused as corrupt (as the kernel does); NODATASUM files are read unverified
- **btrfs** : tree blocks must carry the generation and owner their parent records (stale or misdirected writes refused, other DUP copy tried)
- **btrfs** : superblock mirrors used only when the primary has the btrfs magic but is damaged, and only with the same fsid and generation
- **btrfs** : zlib, LZO and zstd compressed extents decompressed (inline and regular)
- **btrfs** : the default subvolume is the root; nested subvolumes and snapshots appear as directories; another subvolume or snapshot can be chosen by id or path
- **btrfs** : the tree log is never replayed (read-only)
- **btrfs** : extent-tree-v2, raid-stripe-tree, zoned and metadump images refused
- **xfs** : the log is never replayed (read-only); a dirty log (unclean unmount) is reported as a volume warning
- **xfs** : CRC32C verified on all v5 metadata read (superblock, AG headers, inodes, bmbt, directory data, attribute and remote blocks); v4 volumes have no checksums
- **xfs** : directory leaf/node hash blocks and free-space btrees are not read
- **zfs** : detection only: `probe` decodes the vdev labels (pool name and GUID, version, config txg, state, vdev tree, features_for_read; SHA-256 label checksums verified) and reports the newest valid uberblock; files cannot be read
- **refs** : detection only: `probe` reports format version, cluster size, serial number (FSRS checksum verified, backup header compared), superblock and current checkpoint; metadata checksums not verified; files cannot be read

## Ce que « validé » veut dire ici

| FS | Validation | Résultat |
|---|---|---|
| ext2/3/4 | 11 variantes `mke2fs` (blocs 1k/4k, htree, inline_data, sans csum/32 bits, meta_bg, bigalloc, casefold, inodes 128 o, ext3, ext2) + GPT/MBR | 494 entrées × 11, 0 écart ; `e2fsck -fn` propre |
| FAT12/16/32 | images `mkfs.vfat` + `mtools` | 0 écart (FAT12 : sous-ensemble) ; mtools tronque les emoji hors BMP (limite de l'outil) |
| exFAT | pilote exFAT du noyau Linux | 179 entrées, 0 écart à 10 ms |
| NTFS | ntfs-3g ; manifeste de référence produit par ntfs-3g lui-même ; `ntfsinfo` ; lowntfs-3g | 194 entrées, 0 écart (liens, liens physiques, ADS, creux, noms hostiles, dates ns, pré-1970, 2040) ; LZNT1, plages creuses et recherche insensible à la casse : 0 écart |
| APFS | image écrite par macOS (dfvfs) + images synthétiques ; libfsapfs | 10 entrées / 123 champs, 0 écart (macOS) ; 2 × 20 entrées / 253 champs, 0 écart (synthétiques) |
| HFS+/HFSX | xorriso, mkfs.hfsplus, dfvfs ; hfsfuse, Sleuth Kit | 6 303 entrées, 0 écart |
| Btrfs | `mkfs.btrfs --rootdir`, 11 variantes ; `btrfs restore` | 194 entrées × 11, 0 écart |
| XFS | `mkfs.xfs -p`, 8 variantes v4/v5 ; `xfs_db rdump`, `getfattr` | 3 566 entrées × 8, 0 écart |
| hôte (Linux, btrfs/tmpfs) | tests de transfert | voir `docs/validation.md` |

## Détection seule

- Listés par `capabilities` avec `file_reading = no` : ZFS, ReFS.
- Reconnus par `probe` uniquement : LUKS, BitLocker, LVM2, squashfs, ISO9660, swap.

Dans les deux cas : signature, UUID/label quand disponibles, **aucune lecture**
(erreur `unsupported` explicite). Voir ADR 0005 et 0010.
