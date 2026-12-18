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
| `cargo test -p fsbridge-apfs -- --ignored` (après `scripts/fetch-apfs-fixtures.sh --oracle`) | APFS : image macOS dfvfs et images synthétiques contre libfsapfs ; refus des volumes chiffrés | Docker, réseau (téléchargement épinglé sha256) |
| `cargo test -p fsbridge-hfsplus --test lab_docker -- --ignored` | HFS+ : hybride xorriso, mkfs.hfsplus, dfvfs contre hfsfuse et Sleuth Kit | Docker |
| `cargo test -p fsbridge-btrfs --test lab_btrfs -- --ignored` | Btrfs : 11 variantes mkfs contre `btrfs restore` et la source | Docker (`--privileged` seulement pour l'image noyau, et seulement si btrfs est déjà chargé) |
| `cargo test -p fsbridge-xfs --test lab_xfs -- --ignored` | XFS : variantes v4/v5 contre `xfs_db rdump`, `xfs_repair -n`, `getfattr` | Docker |
| `cargo test -p fsbridge-ntfs --test ntfs_features -- --ignored` | NTFS : LZNT1, creux (plages contre `ntfsinfo`), recherche insensible à la casse contre lowntfs-3g | Docker |
| `cargo test -p fsbridge-fat --test case_tz` | recherche insensible à la casse FAT/exFAT et `--fat-utc-offset` contre les réponses enregistrées du noyau, de mtools et de fsck.exfat | — |
| `cargo test -p fsbridge-cli --test lab_foreign fat_exfat_case -- --ignored` | régénère et compare ces réponses (`FSBRIDGE_UPDATE_FIXTURES=1` met à jour les fixtures) | Docker (`--privileged` seulement pour attacher des images jetables en boucle) |
| `cargo test -p fsbridge-apfs --test decmpfs -- --ignored` et `cargo test -p fsbridge-hfsplus --test decmpfs -- --ignored` | decmpfs : compresseurs indépendants (zlib Python, lzfse d'Apple), libfsapfs, libfshfs, hfsfuse | Docker |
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
| APFS | macOS (images publiques dfvfs, sha256 épinglés) ; constructeur synthétique du projet | libfsapfs (C, indépendant) ; contenu documenté par dfvfs |
| HFS+/HFSX | `xorriso -hfsplus` (libisofs), `mkfs.hfsplus`, images dfvfs | hfsfuse ; The Sleuth Kit ; `fsck.hfsplus` |
| Btrfs | `mkfs.btrfs --rootdir` (11 variantes : sommes xxhash/sha256/blake2, nœuds 4k/64k, zlib/lzo/zstd, DUP, mixte, sous-volumes) | `btrfs restore` ; manifeste de la source ; `btrfs check --readonly` |
| XFS | `mkfs.xfs -p` (v4, v5, blocs 512 o à 64 KiB, répertoires 8k, inodes 2k) + images éditées (journal sale, ACL) | `xfs_db rdump` ; `xfs_repair -n` ; `getfattr` ; source |
| FAT/exFAT (casse, fuseau) | `mkfs.vfat`/`mkfs.exfat` + noms Unicode (grec, cyrillique, ß/ẞ, ı/İ, pleine chasse, alias 8.3), tables up-case modifiées | pilotes noyau vfat/exfat montés en lecture seule (`time_offset=`), mtools, fsck.exfat |
| decmpfs (APFS, HFS+) | constructeur synthétique APFS, volumes HFS+ fabriqués à la main ; flux produits par zlib (Python) et lzfse d'Apple | libfsapfs, libfshfs, hfsfuse ; contenu d'origine |
| montage | `fsbridge mount` | lecture directe de la même image |
| transfert | moteur | arbre attendu ; hachages ; `verify` |
| reprise après SIGKILL | `fsbridge copy` réel tué (`kill -KILL`) à 8 points, puis `fsbridge resume` (conteneur Alpine) | `rsync -aHAXc -n -i` contre une copie non interrompue ; `rsync -rlHDc` et `diff -r` contre la source ; `fsbridge verify` |

## Injection de fautes

`FaultyDevice` (plages défectueuses, déconnexion après N octets),
`CorruptingWriter` (corruption silencieuse côté destination), corruption
d'un octet d'inode, annulation en cours de transfert puis reprise. Résultats
attendus et vérifiés : un seul fichier en `device_error`, transfert
`Partial`/`Cancelled` à la déconnexion, corruption détectée par BLAKE3 et
SHA-256 (jamais validée), non détectée par `fast` (documenté), reprise au
bon octet avec hachages corrects.

## Résultats (2026-12-18, Linux x86_64, `main` après fusion des 5 chantiers)

- `cargo test --workspace` : 206 tests réussis, 0 échec, 15 ignorés (labos
  Docker, lancés séparément).
- CI GitHub : Linux, Windows et macOS natifs au vert.
- ext4 : 11 variantes × 494 entrées, 0 écart ; GPT et MBR à 2 partitions.
- FAT/exFAT/NTFS : 0 écart (voir `docs/capabilities.md`).
- NTFS (nouveautés) : 31 + 28 entrées ; contenu = vue disque de ntfs-3g pour
  24/24 et 21/21 fichiers ; plages de données = `ntfsinfo` pour tous ; 22
  fichiers compressés (18 LZNT1 non résidents), 9 creux ; 232 recherches
  insensibles à la casse identiques à lowntfs-3g. **Observation** : pour 2
  fichiers incompressibles écrits dans un répertoire compressé, ntfs-3g a
  écrit sur disque un contenu différent de la source (sa vue en session était
  correcte) ; ntfs-3g remonté et FSBridge relisent le même contenu disque.
- APFS : image macOS dfvfs contre libfsapfs : 10 entrées, 123 champs, 0
  écart ; images synthétiques (arbres multi-niveaux, noms hachés et non
  hachés, lien physique) : 2 × 20 entrées, 253 champs, 0 écart ; volume
  chiffré refusé.
- HFS+ : 6 303 entrées comparées à des lecteurs indépendants, 0 écart
  (hybride xorriso : 3 145 entrées = hfsfuse ; images dfvfs et APM). Les
  écarts avec la **source** viennent de l'outil d'écriture (xorriso renomme
  les noms invalides ou en collision, normalise en NFD, ne crée pas de liens
  physiques).
- Btrfs : 11 variantes × 194 entrées contre `btrfs restore` et 197 contre la
  source, 0 écart ; `btrfs check` propre.
- XFS : 8 variantes (v5 blocs 1k/4k/64k, répertoires 8k, inodes 2k, v5 sans
  bigtime, v4, v4 512 o sans ftype) × 3 566 entrées contre la source et
  `xfs_db rdump`, 309 xattrs (tous espaces de noms) contre `getfattr`, 0
  écart. `xfs_db rdump` (xfsprogs 7.3) écrit en zéros les valeurs d'xattrs
  distantes : ces valeurs sont vérifiées contre la source seulement.
- FAT/exFAT, casse : 43 recherches. FAT contre vfat noyau : 30/43 identiques ;
  les 13 écarts forment une liste vérifiée (10 replis non ASCII confirmés par
  mtools — vfat est monté en `iocharset=ascii` —, 2 noms ambigus refusés, le
  point final). FAT contre mtools : 37/43 (ẞ↔ß et ı↔I selon la libc, 4 noms en
  collision). exFAT contre exfat noyau : 42/43 (le point final), aussi avec une
  table up-case modifiée (ж→З), qui change bien le résultat. NameHash faux :
  3 recherches signalées corrompues (le noyau ne trouve rien). 4 tables
  inutilisables : jamais un autre fichier que le noyau ; 17 variantes refusées
  par image.
- FAT/exFAT, fuseau : 210 lignes (image, décalage, fichier) identiques au
  noyau avec `time_offset=0/120/-330` (FAT) et `0/120` (exFAT).
- decmpfs : 20 flux de compresseurs indépendants décodés à l'identique ; APFS
  41 fichiers et HFS+ 40 fichiers tous identiques à l'original. Accord avec
  les lecteurs indépendants : chaque type décodé, sauf le type 1, est identique
  octet pour octet à au moins l'un d'eux. Les écarts suivent des règles
  vérifiées dans leur source : libfsapfs ne lit ni le type 1 ni le type 12,
  libfshfs n'a pas de type 1, hfsfuse n'a pas les types 1, 9 et 10. Le type 1
  n'est vérifié que contre l'original. Fuzz par mutation : 6 000 + 300 + 300
  mutants, 0 panique. **Aucune image écrite par macOS** n'a pu servir.
- Plan en flux : `large_tree.rs` (plan et rapport identiques en mémoire et
  après débordement), injection de faute dans le fichier de débordement,
  `DoneSet` contre un modèle, journal d'une version précédente repris ; à la
  main : copie interrompue avec l'ancien binaire reprise par le nouveau,
  200 000 fichiers, `verify` 200 000 ok.
- Reprise après arrêt brutal (`crates/fsbridge-cli/tests/crash_resume.rs`,
  `scripts/lab-crash-resume.sh`) : reproduit d'abord sur l'ancien code (tué
  à 30 et 40 entrées sur 513 : `resume` refusé, « 0 entries already done »,
  13 collisions). Après correction : sur l'hôte, 13 processus tués
  (`verified` 7, `strict` 3, `preserve` 3) ; dans le conteneur, 2 × 8
  processus tués (`verified`, `strict`) : `resume` code 0, 0 différence
  rsync contre la copie de référence (contenu, modes, dates, liens,
  xattrs, fifo) et contre la source, 0 différence `diff -r`, aucun `.part`
  restant, `verify` code 0 (2 exécutions complètes du labo) ; 1 à 2 entrées
  re-vérifiées dans 3 à 4 des 16 essais (la fenêtre entre mise en place et
  `done` est maintenant étroite). Fenêtres
  exactes testées sans processus (`journal_crash.rs`) : fin de journal
  déchirée ou remplie de zéros, ligne corrompue suivie d'enregistrements
  valides (refus), entrées `started` déjà en place (fichier identique ou
  différent, lien physique, lien symbolique correct ou faux).
- `verify` en flux : index contre un modèle (20 000 destinations, états
  successifs, avec et sans débordement, < 48 o par entrée hors journal) ;
  1 M entrées : 157 MiB et 24 s contre 1 006 MiB et 730 s
  (`benchmarks/README.md`).
- Fuzz : 0 panique échappée (voir `docs/security.md`), y compris par
  mutation des vraies images APFS (100 000 mutants), HFS+, Btrfs, XFS et NTFS.
