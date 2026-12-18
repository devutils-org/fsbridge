| FS | backend | detection | directory_listing | file_reading | random_access | metadata | symlinks | hard_links | extended_attributes | acl | sparse_files | compression | encryption | write |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| ext2/ext3/ext4 | fsbridge-ext4 (pure Rust) | full | partial* | full | full | full | full | full | full | partial* | full | not_applicable | partial* | no |
| fat12/16/32 | fsbridge-fat (pure Rust) | full | full | full | full | partial* | not_applicable | not_applicable | not_applicable | not_applicable | not_applicable | not_applicable | not_applicable | no |
| exfat | fsbridge-fat (pure Rust) | full | full | full | full | partial* | not_applicable | not_applicable | not_applicable | not_applicable | partial* | not_applicable | not_applicable | no |
| ntfs | fsbridge-ntfs (pure Rust, `ntfs` crate) | full | full | partial* | full | partial* | partial* | full | partial* | no | partial* | no | no | no |
| apfs | none | full | no | no | no | no | no | no | no | no | no | no | no | no |
| hfsplus | none | full | no | no | no | no | no | no | no | no | no | no | no | no |
| btrfs | none | full | no | no | no | no | no | no | no | no | no | no | no | no |
| xfs | none | full | no | no | no | no | no | no | no | no | no | no | no | no |
| zfs | none | full | no | no | no | no | no | no | no | no | no | no | no | no |
| refs | none | full | no | no | no | no | no | no | no | no | no | no | no | no |

- **ext2/ext3/ext4** / directory_listing: linear and htree read linearly; casefold lookups are exact-match
- **ext2/ext3/ext4** / acl: POSIX ACLs exposed as system.posix_acl_* xattrs (Linux VFS format); richacl raw
- **ext2/ext3/ext4** / encryption: fscrypt detected, encrypted inodes refused
- **fat12/16/32** / metadata: timestamps are local time without zone (read as UTC); DOS attributes
- **exfat** / metadata: 10 ms timestamps with UTC offset when recorded; DOS attributes
- **exfat** / sparse_files: bytes beyond ValidDataLength read as zeros
- **ntfs** / file_reading: compressed (LZNT1), EFS-encrypted and dedup/cloud reparse files are refused
- **ntfs** / metadata: timestamps (100 ns) and Windows attributes; no POSIX mode/owner, no ACL (security descriptors not translated)
- **ntfs** / symlinks: symlink, junction and WSL reparse points; absolute Windows targets are returned verbatim
- **ntfs** / extended_attributes: named data streams exposed as user.* (ntfs-3g mapping); $EA not read
- **ntfs** / sparse_files: sparse runs read as zeros; holes are not reported to the copier
- **ext2/ext3/ext4** : journal is never replayed (read-only); crc32c checksums verified for superblock, inodes, extent, directory and xattr blocks
- **fat12/16/32** : 8.3-only names with OEM bytes >= 0x80 are decoded as code page 437
- **exfat** : entry-set checksums are verified
- **ntfs** : $LogFile is never replayed; a dirty volume is reported; valid data length is honoured (bytes past it read as zeros); MFT metafiles ($MFT, $Extend, ...) are hidden
- **apfs** : detection only (container); read backend planned (P1)
- **hfsplus** : detection only
- **btrfs** : detection only
- **xfs** : detection only
- **zfs** : detection only
- **refs** : detection only

## Ce que « validé » veut dire ici

| FS | Validation | Résultat |
|---|---|---|
| ext2/3/4 | 11 variantes `mke2fs` (blocs 1k/4k, htree, inline_data, sans csum/32 bits, meta_bg, bigalloc, casefold, inodes 128 o, ext3, ext2) + GPT/MBR | 494 entrées × 11, 0 écart ; `e2fsck -fn` propre |
| FAT12/16/32 | images `mkfs.vfat` + `mtools` | 0 écart (FAT12 : sous-ensemble) ; mtools tronque les emoji hors BMP (limite de l'outil) |
| exFAT | pilote exFAT du noyau Linux | 179 entrées, 0 écart à 10 ms |
| NTFS | ntfs-3g ; manifeste de référence produit par ntfs-3g lui-même | 194 entrées, 0 écart (liens, liens physiques, ADS, creux, noms hostiles, dates ns, pré-1970, 2040) |
| hôte (Linux, btrfs/tmpfs) | tests de transfert | voir `docs/validation.md` |

## Détection seule

- Listés par `capabilities` avec `file_reading = no` : APFS, HFS+, Btrfs, XFS,
  ZFS, ReFS.
- Reconnus par `probe` uniquement : LUKS, BitLocker, LVM2, squashfs, ISO9660, swap.

Dans les deux cas : signature, UUID/label quand disponibles, **aucune lecture**
(erreur `unsupported` explicite). Voir ADR 0005 pour APFS.
