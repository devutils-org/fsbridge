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
| `cargo test -p fsbridge-btrfs --test lab_btrfs_multidev -- --ignored` | Btrfs multi-périphériques (RAID1, RAID10, RAID0, RAID1C3, SINGLE sur 2, RAID5) et choix du sous-volume contre le montage lecture seule du noyau et `btrfs subvolume list` ; membres absents, copies endommagées ; CLI | Docker `--privileged` (boucles sur images jetables), btrfs déjà chargé dans le noyau |
| `cargo test -p fsbridge-xfs --test lab_xfs -- --ignored` | XFS : variantes v4/v5 contre `xfs_db rdump`, `xfs_repair -n`, `getfattr` | Docker |
| `cargo test -p fsbridge-xfs --test lab_xfs_rt -- --ignored` | XFS temps réel : 9 variantes (classique rextsize 1/4/5/256 blocs, v4, groupes temps réel, zoned externe et interne) écrites par le noyau Linux d'un invité QEMU, contre le montage noyau `ro,rtdev=` et `xfs_db -R rdump` ; refus sans l'image temps réel ; mauvaise image, image tronquée ; CLI `--xfs-rtdev` | Docker ; `/dev/kvm` conseillé (repli TCG) |
| `cargo test -p fsbridge-ntfs --test ntfs_features -- --ignored` | NTFS : LZNT1, creux (plages contre `ntfsinfo`), recherche insensible à la casse contre lowntfs-3g | Docker |
| `cargo test -p fsbridge-probe --test lab_zfs -- --ignored` | ZFS : étiquettes et uberblocks de 6 pools `ztest` (ashift 9/12/13, miroir, raidz2, dRAID, spares, l2cache) contre `zdb -l -u` et l'uberblock choisi par `zdb -e -u` ; dégâts (uberblock le plus récent, étiquette 0) ; refus de `ls` ; fuzz | Docker |
| `FSBRIDGE_REFS_IMAGES=$(scripts/fetch-refs-fixtures.sh) cargo test -p fsbridge-probe --test lab_refs -- --ignored` | ReFS : 9 volumes écrits par Windows (corpus forefst, CC BY 4.0) contre leur manifeste ; cohérence en-tête/copie/superbloc/points de contrôle ; fuzz | réseau (2,9 Go, sha256 épinglés), ~3 Go disque |
| `cargo test -p fsbridge-fat --test case_tz` | recherche insensible à la casse FAT/exFAT (dont 1 422 variantes de casse sur 689 caractères et les noms à point ou espace final) et `--fat-utc-offset` contre les réponses enregistrées du noyau, de mtools et de fsck.exfat | — |
| `cargo test -p fsbridge-cli --test fat_trailing_names` | `ls`, `stat`, `copy` de noms FAT/exFAT finissant par un point ou une espace (fixtures ci-dessus) | — |
| `cargo test -p fsbridge-cli --test lab_foreign fat_exfat_case -- --ignored` | régénère et compare ces réponses (`FSBRIDGE_UPDATE_FIXTURES=1` met à jour les fixtures) | Docker (`--privileged` seulement pour attacher des images jetables en boucle) |
| `cargo test -p fsbridge-apfs --test decmpfs -- --ignored` et `cargo test -p fsbridge-hfsplus --test decmpfs -- --ignored` | decmpfs : compresseurs indépendants (zlib Python, lzfse d'Apple), libfsapfs, libfshfs, hfsfuse | Docker |
| `cargo test -p fsbridge-cli --test lab_fastcopy -- --ignored --nocapture` | `--fast-copy` (ADR 0011) sur tmpfs, ext4, Btrfs, XFS (images jetables montées dans le conteneur ; un FS non enregistré dans le noyau est sauté, jamais chargé) et tmpfs → Btrfs, contre `sha256sum`, `cp --reflink=always`, `filefrag -v` ; temps (`FSBRIDGE_FASTCOPY_MIB`, 256 par défaut) | Docker (`--privileged` seulement pour attacher des images jetables en boucle) |
| `cargo test -p fsbridge-cli --test fast_copy` | `--fast-copy` : même arbre que la copie normale pour chaque mode × niveau, repli sur refus du noyau, EIO = échec, données fausses du « noyau » détectées et jamais validées, source image jamais concernée | — |
| `scripts/lab.sh [--quick]` | fmt, clippy `-D warnings`, tous les tests, labo étranger, fuzz court | Docker (sinon sauté, affiché) |
| `scripts/fuzz.sh <dir-images> [N] [graines]` | fuzz par mutation de toutes les images d'un répertoire (lecteurs avec `mutfuzz`, sonde dont ZFS/ReFS avec `probefuzz`) | — |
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
| Btrfs multi-périphériques | `mkfs.btrfs -d raid1/raid10/raid0/raid1c3/single/raid5 -m raid1(c3)` sur 2 à 4 images jetables en boucle, peuplées par le pilote noyau (sous-volumes, sous-volume imbriqué, instantanés ro/rw, compression zstd) | montage noyau `-o ro` (racine et chaque `subvol=`), `btrfs subvolume list -p -u -q` / `-r`, `btrfs check --readonly` |
| XFS | `mkfs.xfs -p` (v4, v5, blocs 512 o à 64 KiB, répertoires 8k, inodes 2k) + images éditées (journal sale, ACL) | `xfs_db rdump` ; `xfs_repair -n` ; `getfattr` ; source |
| XFS temps réel | `mkfs.xfs -r rtdev=` puis fichiers écrits par le pilote XFS du noyau (Alpine linux-virt 7.3, `CONFIG_XFS_RT=y`) dans un invité QEMU jetable lancé dans Docker : `chattr +r` (`xfs_io`), répertoire `rtinherit`, creux, préallocation, `O_DIRECT`, 300 îlots (BMBT), 40 MiB sur plusieurs groupes | montage noyau en lecture seule (`rtdev=`) ; `xfs_db -R rdump` ; `xfs_repair -n` ; drapeau temps réel vu par `xfs_io stat` |
| FAT/exFAT (casse, fuseau) | `mkfs.vfat`/`mkfs.exfat` + noms Unicode (grec, cyrillique, ß/ẞ, ı/İ, pleine chasse, alias 8.3), tables up-case modifiées ; `wide/` : 689 caractères (Latin-1, Latin étendu A, grec, cyrillique complets ; échantillons Latin B/C/D, API, arménien, géorgien, cherokee, symboles K/Å/Ω, chiffres romains, lettres cerclées, pleine chasse, ligatures, glagolitique, copte ; deseret, osage, adlam hors BMP en exFAT) ; `trail/` : noms à point(s) ou espace final écrits octet par octet dans les entrées (aucun outil ne les crée) | pilotes noyau vfat/exfat montés en lecture seule (`time_offset=`), mtools, fsck.exfat |
| decmpfs (APFS, HFS+) | constructeur synthétique APFS, volumes HFS+ fabriqués à la main ; flux produits par zlib (Python) et lzfse d'Apple | libfsapfs, libfshfs, hfsfuse ; contenu d'origine |
| ZFS (détection) | `ztest` (OpenZFS 2.4.5 en espace utilisateur, Alpine 3.23) sur fichiers | `zdb -l -u` (étiquettes, anneaux) ; `zdb -e -u` (uberblock retenu par l'import) |
| ReFS (détection) | Windows 10 et 11 (corpus forefst, DOI 10.5281/zenodo.24747110) | manifeste du corpus (version, cluster) ; somme FSRS documentée par Microsoft |
| montage | `fsbridge mount` | lecture directe de la même image |
| transfert | moteur | arbre attendu ; hachages ; `verify` |
| copie rapide hôte | `fsbridge copy --fast-copy` sur tmpfs/ext4/Btrfs/XFS montés depuis des images jetables | `sha256sum` (coreutils) ; `cp --reflink=always` (peut-on cloner ?) ; `filefrag -v` (extents `shared`) ; copie normale (`never`) |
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

- `cargo test --workspace` : 246 tests réussis, 0 échec, 25 ignorés (labos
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
- APFS, **volume réel écrit par macOS** (SSD USB du propriétaire, lecture seule,
  2026-12-18) contre libfsapfs 20261030 : 554 802 entrées (500 075 fichiers,
  54 099 répertoires, 628 liens symboliques), 99,6 GiB hachés en SHA-256 des
  deux côtés : mêmes chemins, types, tailles, dates et contenus, **0 écart**,
  dont 4 261 fichiers compressés decmpfs. Seule différence : la taille des liens
  symboliques (FSBridge donne la longueur de la cible, comme `lstat` sous
  macOS ; libfsapfs donne 0). Aucun lien physique sur ce volume. Outil :
  exemple `apfs-manifest` ; aucun contenu du disque n'est versionné.
- **Volumes réels du même SSD** (lecture seule, 2026-12-19) contre le pilote
  du noyau Linux (loop en lecture seule `losetup -r`, montage `ro` sans rejeu
  du journal ; `scripts/real-disk-oracle.sh` + exemple `fs-manifest`) :
  FAT32 : 617 entrées, 258 MiB, 0 écart (hors permissions, que FAT ne stocke
  pas : FSBridge n'en invente pas, le noyau affiche 0755) ; ext4 : 33 entrées,
  110 Go, 0 écart ; Btrfs (installation Linux, sous-volumes imbriqués) :
  738 977 entrées (613 517 fichiers dont 44 069 liens physiques, 50 303 liens
  symboliques, 22 fichiers spéciaux), 150 Go hachés, 0 écart sur chemins,
  types, tailles, permissions, dates, SHA-256 et cibles de liens.
- HFS+ : 6 303 entrées comparées à des lecteurs indépendants, 0 écart
  (hybride xorriso : 3 145 entrées = hfsfuse ; images dfvfs et APM). Les
  écarts avec la **source** viennent de l'outil d'écriture (xorriso renomme
  les noms invalides ou en collision, normalise en NFD, ne crée pas de liens
  physiques).
- Btrfs : 11 variantes × 194 entrées contre `btrfs restore` et 197 contre la
  source, 0 écart ; `btrfs check` propre.
- Btrfs multi-périphériques : 4 684 entrées comparées au montage noyau, 0
  écart (RAID1, RAID10, RAID0, RAID1C3, SINGLE sur 2 : racine 286 entrées et
  les 5 sous-volumes par chemin et par id ; listes de sous-volumes identiques
  à `btrfs subvolume list` : id, parent, génération, uuid, uuid parent,
  lecture seule). Dégradé : RAID1 sans l'un ou l'autre membre, RAID10 sans un
  membre, RAID1C3 avec un seul membre → identique au noyau ; RAID0 ou SINGLE
  sans un membre, RAID10 sans une paire miroir → refus explicite. Copies
  endommagées : données d'un membre RAID1 (768 blocs) ou RAID10 → données
  exactes ; deux copies endommagées en secteurs alternés → exactes ; même
  secteur sur les deux → erreur `corrupt` citant chaque copie ; 59 blocs
  d'arbre d'un membre endommagés → identique au noyau. RAID5 : liste lisible,
  données refusées. Seule différence admise : la date des répertoires
  fictifs d'instantané (le noyau met l'heure courante). Fixtures RAID1/RAID10
  écrites par le noyau committées (`tests/multidev.rs`, sans Docker), CLI
  testée dessus (`fsbridge-cli/tests/btrfs_multidev.rs`). Fuzz par mutation
  des quatre membres RAID10 (superblocs et blocs d'arbre, sommes recalculées)
  : 3 000 mutants à la main, 48 à chaque `cargo test`, 0 panique.
- XFS : 8 variantes (v5 blocs 1k/4k/64k, répertoires 8k, inodes 2k, v5 sans
  bigtime, v4, v4 512 o sans ftype) × 3 566 entrées contre la source et
  `xfs_db rdump`, 309 xattrs (tous espaces de noms) contre `getfattr`, 0
  écart. `xfs_db rdump` (xfsprogs 7.3) écrit en zéros les valeurs d'xattrs
  distantes : ces valeurs sont vérifiées contre la source seulement.
- FAT/exFAT, casse : 43 recherches. FAT contre vfat noyau : 31/43 identiques ;
  les 12 écarts forment une liste vérifiée (10 replis non ASCII confirmés par
  mtools — vfat est monté en `iocharset=ascii` —, 2 noms ambigus refusés).
  FAT contre mtools : 36/43 (ẞ↔ß et ı↔I selon la libc, 4 noms en collision,
  mtools ne retire pas le point final). exFAT contre exfat noyau : 43/43,
  aussi avec une table up-case modifiée (ж→З), qui change bien le résultat.
  NameHash faux : 4 recherches signalées corrompues (le noyau ne trouve
  rien). 4 tables inutilisables : jamais un autre fichier que le noyau ; 17
  variantes refusées par image.
- FAT/exFAT, casse étendue (`wide/`) : 1 422 recherches (nom exact, majuscule
  et minuscule Unicode simples et complètes, allers-retours, paires
  spéciales ß/ẞ/SS, ı/İ/i/I, ſ, K/Å/Ω, µ, ς, ϐ/ϑ/ϕ/ϖ/ϰ/ϱ/ϵ, ǅ/ǈ). Le fichier
  atteint est identifié par sa date (unique). exFAT contre exfat noyau :
  1 422/1 422 identiques (1 287 trouvés). FAT (table recommandée, celle que
  `mkfs.exfat` écrit) contre exfat noyau : 1 410/1 410 (fichiers BMP) ; contre
  vfat noyau : les 687 recherches qu'il résout, identiques. Contre mtools
  (`towupper` de musl) : 1 330/1 410 ; 80 écarts, jamais un autre fichier :
  78 paires que la libc replie et la table non (ß/ẞ, ı/I, ſ/s, µ/μ, variantes
  grecques ϐ…ϵ, digrammes ǅ/ǈ/ǲ, ajouts Unicode ≥ 5.1 : latin étendu C/D,
  géorgien mtavruli, cherokee minuscule, cyrillique étendu B, Ͱ/Ϳ/Ϗ…), et
  Ⓐ/ⓐ que la table replie et musl non. 97 paires de casse Unicode simples ne
  sont pas repliées par la table (liste affichée par le test), dont les
  plans hors BMP (deseret, osage, adlam : le noyau ne les replie pas non
  plus).
- FAT/exFAT, point et espace final (`trail/` : `foo`, `foo.`, `dot.`,
  `Bar.`, `sp `, `tr..`, `ts. `, `Été.`) : 26 recherches. Les pilotes vfat et
  exfat répondent pareil : ils listent les 8 noms mais retirent les points
  finaux de la recherche (`FOO.`, `foo..` → `foo` ; `dot.`, `Bar.`, `tr..`,
  `Été.` sont listés et **inaccessibles**), gardent les espaces (`sp `,
  `ts. ` accessibles, `sp` absent). Nos réponses (FAT et exFAT) : identiques
  au noyau sauf 9, voulues — le nom exact listé l'emporte (`foo.` donne
  `foo.`, pas `foo`) et un nom à point final reste accessible à la casse
  près (`DOT.`, `bar.`, `TR..`, `ÉTÉ.`). `fsck.exfat` : volume propre.
- XFS temps réel : 9 variantes (classique rextsize 1, 4, 5 (blocs 1 KiB),
  256 ; v4 rextsize 2 ; groupes temps réel 96 × 2048 blocs et 99 × 2000
  blocs (taille non puissance de 2) ; zoned externe 32 groupes ; zoned
  interne `rtstart`) × 604 entrées, dont 223 fichiers temps réel (435 en
  zoned), identiques au montage noyau `ro,rtdev=` (contenu, modes,
  propriétaires, dates à la ns, xattrs `user.`, liens physiques) et à
  `xfs_db -R rdump`, 0 écart ; `xfs_repair -n` propre. Sans l'image temps
  réel : 214 fichiers lus (dont 2 fichiers temps réel vides, qui n'ont aucun
  bloc), 221 fichiers temps réel refusés explicitement (432 en zoned). Mauvaise image refusée (UUID, absence
  de super-bloc temps réel, CRC) en format à groupes ; avertissement en format
  classique. 900 mutations d'inodes temps réel : 0 panique.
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
- ZFS (détection, 2026-12-18) : `ztest` est aléatoire (vdev, spares et
  l2cache ajoutés en cours de route), les nombres varient d'un tirage à
  l'autre. Dernier tirage complet : 6 pools, 25 fichiers vdev, 791 champs
  identiques à `zdb -l -u` (étiquettes valides et abîmées, configuration,
  arbre de vdev, `features_for_read`, uberblock le plus récent, nombre
  d'uberblocks valides) ; uberblock le plus récent = celui retenu par
  l'import pour les 6 pools ; après corruption de l'uberblock le plus récent
  (4 étiquettes) et de l'étiquette 0 : txg 655 → 654, comme l'import,
  « Bad label cksum » des deux côtés ; `ls` refusé (code 10) ; 7 200
  mutants, 0 panique. (Tirage précédent : 28 fichiers, 1 050 champs.)
  **Observations** : `zdb -l -u` affiche encore un uberblock corrompu (il ne
  contrôle que le nombre magique ; FSBridge suit l'import, qui vérifie la
  somme) ; l'anneau d'un périphérique auxiliaire neuf est un seul bloc de
  128 KiB (uberblock txg 0) ; ce gabarit txg 0, écrit en un bloc de 128 KiB par
  `vdev_label_init`, perd sa somme dès que de vrais uberblocks sont écrits
  dans ce bloc : `zdb -l -u` le liste encore, FSBridge (comme l'import) le
  rejette — le labo compare donc les emplacements à nombre magique valide
  avec `zdb` et vérifie que tout emplacement rejeté est un tel gabarit ; l'import ne revient pas d'un txg si une
  étiquette a été réécrite au txg le plus récent (`vdev_validate`), le test
  de dégâts choisit donc un pool où ce n'est pas le cas.
- ReFS (détection) : 9 volumes Windows (3.4 ×5 dont 64 KiB et 2 TB, 3.7,
  3.9, 3.10, 3.14) : version et cluster = manifeste, somme FSRS correcte,
  version des points de contrôle = en-tête, copie de l'en-tête identique sauf
  le volume mis à niveau (copie restée en 3.4) ; 4 500 mutants, 0 panique.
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
- Copie rapide hôte (`lab_fastcopy`, noyau 7.3.7, Alpine, fichier de
  512 MiB + 200 petits fichiers + 1 vide ; médiane de 3 copies + `sync`,
  images jetables dans un tmpfs, machine partagée avec d'autres travaux :
  temps **indicatifs**) : contenu identique à la source (`sha256sum`) pour
  les 20 copies. `auto` : 201/201 fichiers copiés par `copy_file_range` sur
  tmpfs, ext4 et Btrfs ; sur Btrfs, `filefrag` montre des extents `shared`
  (le noyau a cloné). `reflink` : clones exactement là où `cp
  --reflink=always` réussit (Btrfs : 201 clonés, extents partagés ; tmpfs et
  ext4 : 0, repli avec note EOPNOTSUPP). tmpfs → Btrfs : EXDEV pour les deux
  modes, repli. XFS **sauté** (module non chargé, le labo refuse de le
  charger) : couvert seulement par la CI. Temps (s, `never` / `auto` /
  `reflink`) : Btrfs `verified` 0,59 / 0,30 / 0,29 et `fast` 0,40 / 0,38 /
  0,36 ; ext4 `verified` 1,14 / 1,03 / 0,72 (le `reflink` y est une copie
  normale : l'écart mesure le bruit) ; tmpfs `verified` 0,76 / 0,61 / 0,62.
