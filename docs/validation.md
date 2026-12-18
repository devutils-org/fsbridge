# Laboratoire de validation

Tout est reproductible : données semées (`SplitMix64`, graine 42 par défaut),
dates fixes (`E2FSPROGS_FAKE_TIME`, UUID et graine de hachage fixés), images
jetables dans des répertoires temporaires. **Aucun disque de l'hôte n'est
utilisé.**

## Commandes

| Commande | Contenu | Prérequis |
|---|---|---|
| `cargo test --workspace` | unitaires, proptest, laboratoire ext4 (11 variantes + GPT/MBR), transfert, CLI de bout en bout, montage FUSE | e2fsprogs, sfdisk ; FUSE pour le montage (sinon *SKIPPED* affiché) |
| `cargo test -p fsbridge-cli --test lab_foreign -- --ignored` | FAT12/16/32, exFAT, NTFS (+ oracle ntfs-3g, test `initialized_size`, copie exFAT → hôte) | Docker |
| `scripts/lab.sh [--quick]` | fmt, clippy `-D warnings`, tous les tests, labo étranger, fuzz court | Docker (sinon sauté, affiché) |
| `scripts/fuzz.sh <dir-images> [N] [graines]` | fuzz par mutation de toutes les images d'un répertoire | — |
| `scripts/cross.sh [image]` | matrice de compilation croisée + tests de fumée émulés | zig, cargo-zigbuild, Docker |
| `benchmarks/run.sh` | mesures de performance (voir `benchmarks/README.md`) | Docker (rsync) |
| `fsbridge-lab gen|manifest|images|compare|bench-data|evict|measure` | briques du laboratoire | — |

## Jeu de données

`fsbridge-lab gen` crée : fichiers vides, texte, petits, aléatoires 1 MiB,
gros fichier, fichiers creux (32 MiB avec trous, fichier entièrement creux),
signatures de formats, noms Unicode NFC/NFD/emoji/grec/japonais, nom de
255 octets, 40 niveaux d'imbrication, centaines de fichiers, liens
(relatif, absolu, cassé, vers répertoire, boucle, lien lent > 60 octets),
liens physiques (2 et 3 noms), modes (755, 600, 4755, 444, 664, sticky,
FIFO), noms hostiles (README/readme, `con.txt`, `AUX`, `a:b.txt`,
`what?.txt`, `star*`, `trailing.`, `trailing `, `pipe|`, `back\slash`,
Latin-1 invalide en UTF-8), dates (ns, avant 1970, 2040, secondes impaires),
xattrs `user.*` (dont 900 octets), un dépôt git à dates fixes.
`--fat-safe` restreint au représentable sur FAT/exFAT/NTFS.

## Oracles

| Cible | Producteur des images | Référence |
|---|---|---|
| ext2/3/4 | `mke2fs -d` + `debugfs -w` (ns, 2040, avant 1970, propriétaires) | manifeste de la source corrigé des limites connues de `mke2fs -d` ; `e2fsck -fn` |
| FAT12/16/32 | `mkfs.vfat` + `mcopy` (mtools) | manifeste de la source |
| exFAT | `mkfs.exfat` + pilote noyau Linux (boucle dans un conteneur jetable) | manifeste de la source |
| NTFS | `mkntfs` + `ntfs-3g` | manifeste de la source **et** manifeste produit par ntfs-3g |
| montage | `fsbridge mount` | lecture directe de la même image |
| transfert | moteur | arbre attendu ; hachages ; `verify` |

## Injection de fautes

`FaultyDevice` (plages défectueuses, déconnexion après N octets),
`CorruptingWriter` (corruption silencieuse côté destination), corruption
d'un octet d'inode, annulation en cours de transfert puis reprise. Résultats
attendus et vérifiés : un seul fichier en `device_error`, transfert
`Partial`/`Cancelled` à la déconnexion, corruption détectée par BLAKE3 et
SHA-256 (jamais validée), non détectée par `fast` (documenté), reprise au
bon octet avec hachages corrects.

## Résultats (2026-12-18, Linux x86_64)

- `cargo test --workspace` : 40 tests réussis, 0 échec, 1 ignoré (labo
  étranger, lancé séparément : réussi).
- ext4 : 11 variantes × 494 entrées, 0 écart ; GPT et MBR à 2 partitions.
- FAT/exFAT/NTFS : 0 écart (voir `docs/capabilities.md`).
- Fuzz : 0 panique échappée (voir `docs/security.md`).
- Compilation croisée et tests de fumée émulés : voir le rapport final.
