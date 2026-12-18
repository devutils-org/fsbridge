# Architecture

```
                 ┌──────────────────────────── fsbridge-cli ────────────────────────────┐
                 │ scan probe info ls stat cat hash copy resume verify transfers compare │
                 │ capabilities restore-metadata mount unmount doctor completions        │
                 └───────┬───────────────────────────┬──────────────────────┬────────────┘
                         │                           │                      │ (optionnel)
                 fsbridge-engine              fsbridge-transfer       fsbridge-mount (FUSE, ro)
          Location, sonde, choix backend   plan → exec → journal
                         │                           │
     ┌───────────────────┼─────────────────┐   fsbridge-metadata (politiques, noms, sidecar)
     │                   │                 │   fsbridge-integrity (BLAKE3 / SHA-256)
fsbridge-partition  fsbridge-probe   backends lecteurs (FilesystemReader)
  MBR/EBR, GPT       signatures      ├─ fsbridge-ext4   ext2/3/4   (Rust pur, maison)
                                     ├─ fsbridge-fat    FAT12/16/32, exFAT (Rust pur, maison)
                                     ├─ fsbridge-ntfs   NTFS (crate `ntfs` + correctifs)
                                     ├─ fsbridge-apfs   APFS (maison)  ┐ fsbridge-decmpfs
                                     ├─ fsbridge-hfsplus HFS+/HFSX     ┘ (zlib/LZVN/LZFSE)
                                     ├─ fsbridge-btrfs  Btrfs (maison)
                                     ├─ fsbridge-xfs    XFS (maison)
                                     └─ fsbridge-native hôte (lecture ET écriture, via le noyau)
                         │
                 fsbridge-block : BlockDevice (lecture seule, bornes vérifiées),
                 FileDevice, cache LRU, SliceDevice (partition), FaultyDevice (tests)
                         │
                 fsbridge-core : FsError, Metadata, VPath, FsName, Capabilities, traits
```

## Contrats

- **`BlockDevice`** : `read_at(offset, buf)` remplit tout le tampon ou échoue ;
  toute lecture hors bornes renvoie `OutOfBounds` (calcul en `checked_add`).
- **`FilesystemReader`** : identifiants de nœud opaques (`u64`), `read_dir`,
  `metadata`, `read_at`, `read_link`, `xattrs`, `data_ranges` (plages allouées
  pour les fichiers creux), `lookup_in`. Les champs de métadonnées que la
  source ne connaît pas valent `None` : jamais de valeur inventée.
- **`FilesystemWriter`** (hôte uniquement) : création **sans écrasement**
  (`renameat2(RENAME_NOREPLACE)`), fichiers temporaires `.part`, contrôle que
  les composants parents ne sont pas des liens symboliques.
- **`Capabilities`** : chaque backend déclare ce qu'il supporte réellement
  (`full`, `partial` + raison, `no`, `not_applicable`).

## Flux d'une copie

1. `Location::parse` : `img:/chemin`, `img@N:/chemin`, `/dev/sdb1:/chemin` ou
   chemin hôte. Une image multi-partitions sans `@N` est refusée (ambiguïté).
2. Sonde (`probe`) → backend → `FilesystemReader`.
3. Sondage empirique de la destination (casse, liens, xattrs, type de FS).
4. `negotiate()` + `build_plan()` : traduction des noms, collisions, liens
   physiques, cycles, contrôle d'espace libre, politique strict/compatible/preserve.
5. `execute()` : répertoires → fichiers (pool de workers, plus gros d'abord,
   lecteur + canal borné pour les gros fichiers, hachage en flux, relecture de
   vérification ; `--fast-copy` : copie par le noyau puis hachage séparé de
   la source, ADR 0011) → liens et fichiers spéciaux → métadonnées des répertoires
   (de bas en haut) → sidecar.
6. Journal JSONL tout du long ; rapport final (JSON ou texte) ; code de sortie.

## Crates et `unsafe`

| Crate | `unsafe` | Pourquoi |
|---|---|---|
| core, partition, probe, ext4, fat, ntfs, apfs, hfsplus, decmpfs, btrfs, xfs, integrity, transfer, engine, mount | **interdit** (`forbid`) | parseurs d'entrées hostiles |
| block | ioctl `BLKSSZGET` (taille de secteur) | documenté dans `file.rs` |
| native | `utimensat`, `lchown`, `*xattr`, `statvfs`, `statfs`, `renameat2`, `posix_fadvise`, `mkfifo`, `copy_file_range`, `ioctl(FICLONE)`, `fclonefileat` | appels système sans équivalent std |
| metadata | `geteuid`/`getegid` | savoir si l'on peut appliquer un propriétaire |
| cli | `geteuid` (doctor) | diagnostic |
| testkit | `utimensat`, `posix_fadvise`, `getrusage` | génération de données et mesures |

Chaque bloc `unsafe` porte un commentaire `SAFETY:`.
