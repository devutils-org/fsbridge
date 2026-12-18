# FSBridge

**Lire n'importe quel système de fichiers pris en charge. Transférer
n'importe où. Préserver ce qui compte.**

FSBridge (écosystème DevUtils) lit des systèmes de fichiers étrangers
**depuis des images disque ou des périphériques, sans les monter**, et
transfère leur contenu vers le système de fichiers de l'hôte avec
vérification d'intégrité et traduction explicite des métadonnées.

```console
$ fsbridge probe disque.img
$ fsbridge ls -l disque.img@2:/home
$ fsbridge copy disque.img@2:/home/alice ~/recup            # BLAKE3, relecture vérifiée
$ fsbridge copy --metadata preserve --on-collision rename clef-ntfs.img:/ ./sauvegarde
$ fsbridge verify 20261218-085645-4dbede                    # re-hache source et destination
$ fsbridge mount disque.img@2:/ /mnt/x                       # FUSE, ro,nosuid,nodev,noexec
```

## État réel (2026-12-18)

| Système de fichiers | Lecture | Validé contre |
|---|---|---|
| ext2 / ext3 / ext4 | ✅ complète (sauf fscrypt, compression) | `mke2fs`, `e2fsck`, 11 variantes |
| FAT12 / FAT16 / FAT32 | ✅ | `mkfs.vfat` + mtools ; pilotes vfat/exfat du noyau (casse, point final) |
| exFAT | ✅ | pilote exFAT du noyau Linux |
| NTFS | ✅ dont LZNT1, creux, recherche insensible à la casse ; ⚠️ EFS refusé, ACL non traduites | ntfs-3g, ntfsinfo |
| APFS | ⚠️ partielle : volumes non chiffrés ; decmpfs décodé (sauf types 5, 13/14) | images macOS (dfvfs) + libfsapfs ; oracle macOS petit |
| HFS+ / HFSX | ⚠️ partielle : decmpfs décodé (sauf types 5, 13/14) | xorriso, mkfs.hfsplus, dfvfs ; hfsfuse + Sleuth Kit |
| Btrfs | ✅ SINGLE/DUP, multi-périphériques RAID1/1C3/1C4/RAID0/RAID10 (dégradé tant qu'une copie reste ; ⚠️ RAID5/6 refusé), zlib/lzo/zstd, sous-volumes et instantanés au choix | `btrfs restore`, `btrfs check`, pilote noyau (montage lecture seule) |
| XFS | ✅ v4/v5, tous formats de répertoires et d'attributs ; temps réel (classique, groupes, zoned) avec `--xfs-rtdev` ; ⚠️ `zone_gaps` refusé | `xfs_db rdump`, `xfs_repair -n`, `getfattr` ; noyau Linux (invité QEMU) pour le temps réel |
| ZFS | ❌ détection seule : étiquettes (pool, GUID, version, txg, arbre de vdev, fonctionnalités) et uberblock le plus récent | `zdb` sur pools `ztest` (pas de `zpool create` noyau) |
| ReFS | ❌ détection seule : version, cluster, numéro de série, superbloc, point de contrôle | 9 volumes écrits par Windows (corpus forefst) ; sommes des métadonnées non vérifiées |
| Hôte (Linux) | lecture + écriture ; copie rapide optionnelle `--fast-copy auto\|reflink` (ADR 0011) | tests de transfert ; tmpfs/ext4/Btrfs contre `cp --reflink` |

L'écriture **vers** un système de fichiers étranger n'est pas implémentée
(choix de sécurité, ADR 0001). La matrice détaillée : `fsbridge
capabilities` et [`docs/capabilities.md`](docs/capabilities.md).

| Plateforme | État |
|---|---|
| Linux x86_64 | construit et testé |
| Linux aarch64 | construit ; test de fumée sous qemu-user |
| Windows x86_64 | tests unitaires et d'intégration natifs en CI (`windows-latest`) |
| macOS | tests unitaires et d'intégration natifs en CI (`macos-latest`) |

## Principes

- **Lecture seule** sur toute source : ouverture `O_RDONLY`, aucun rejeu de
  journal, aucune écriture de bloc.
- **Jamais d'écrasement, jamais de suppression de la source**, collisions
  détectées avant d'écrire.
- **Aucune perte silencieuse** : chaque métadonnée perdue ou transformée est
  rapportée ; `strict` refuse, `preserve` la conserve dans un manifeste.
- **Intégrité** : BLAKE3 (défaut) ou SHA-256, niveaux `fast`, `verified`
  (défaut), `strict`.
- **Reprise** : `resume` après Ctrl-C ou arrêt brutal (SIGKILL testé) ; une
  entrée interrompue en cours de mise en place est revérifiée, jamais
  écrasée.
- **Entrées hostiles** : parseurs en Rust sans `unsafe`, bornes vérifiées,
  fuzzing.
- **Honnêteté** : ce qui n'est pas fait est refusé avec un message clair et
  listé dans [`docs/limitations.md`](docs/limitations.md).

## Construire

```console
$ cargo build --release            # binaire : target/release/fsbridge
$ cargo test --workspace           # nécessite e2fsprogs + sfdisk pour le labo ext4
$ scripts/lab.sh                   # tout, y compris FAT/exFAT/NTFS (Docker)
```

Rust ≥ 1.80. Aucune dépendance C pour les parseurs ; le montage utilise
FUSE (`/dev/fuse`, `fusermount3`).

## Documentation

- [Architecture](docs/architecture.md) · [CLI et codes de sortie](docs/cli.md)
- [Capacités](docs/capabilities.md) · [Métadonnées](docs/metadata.md)
- [Sécurité](docs/security.md) · [Validation](docs/validation.md)
- [Limites](docs/limitations.md) · [Feuille de route](docs/roadmap.md)
- [Décisions (ADR)](docs/adr/README.md) · [Performances](benchmarks/README.md)
- [Rapport final](docs/RAPPORT.md)

## Licence

Au choix : [MIT](LICENSE-MIT) ou [Apache-2.0](LICENSE-APACHE). Dépendances :
licences permissives uniquement, contrôlées par `cargo deny`.
