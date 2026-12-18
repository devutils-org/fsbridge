# FSBridge — Rapport final

*Date : 2026-12-18 · Révision : voir `git log` · Machine : Linux 7.3.7 x86_64,
Ryzen 9 3900X, 62 GiB, NVMe btrfs.*

Ce rapport distingue toujours **testé** (exécuté ici, résultat observé),
**émulé** (exécuté sous qemu-user ou Wine), **compilé** (sans exécution) et
**non fait**.

## 1. Résumé

FSBridge est un espace de travail Rust de 20 crates (≈ 25 000 lignes de code, ≈ 34 000 avec les tests) qui :

- lit **ext2/3/4, FAT12/16/32, exFAT, NTFS, APFS, HFS+/HFSX, Btrfs et
  XFS** depuis des images ou périphériques, sans montage, en lecture seule
  stricte (APFS et HFS+ : partiellement, voir §3) ;
- détecte en plus ZFS (étiquettes, uberblock le plus récent) et ReFS (en-tête,
  superbloc, point de contrôle), LUKS, BitLocker, LVM2, squashfs, ISO9660, swap
  (sans les lire) ;
- découvre les tables MBR (avec EBR) et GPT ;
- copie vers le système de fichiers de l'hôte avec : concurrence bornée en
  mémoire, BLAKE3/SHA-256, trois niveaux de vérification, journal et reprise
  vérifiée par hash (y compris après un arrêt brutal), `verify` en flux,
  copie rapide hôte → hôte optionnelle (`copy_file_range`, reflink), annulation, dry-run, limitation de débit, contrôle
  d'espace, gestion des fichiers creux, des liens physiques et symboliques,
  traduction des noms et des métadonnées (strict/compatible/preserve) avec
  manifeste restaurable, sans jamais écraser ni supprimer la source ;
- expose optionnellement une image en **montage FUSE lecture seule** ;
- fournit une CLI complète (JSON, codes de sortie stables, journaux
  structurés, complétions) ;
- est accompagné d'un laboratoire reproductible fondé sur des **oracles
  indépendants**, d'un fuzzing par mutation, de mesures de performance avec
  résultats bruts, de `cargo deny`, d'une CI GitHub (Linux, macOS, Windows
  natifs) au vert et de 11 ADR.

## 2. Ce qui fonctionne réellement (testé)

| Domaine | Preuve | Résultat |
|---|---|---|
| ext2/3/4 | 11 variantes `mke2fs` (blocs 1k/4k, htree, inline_data, sans metadata_csum/64 bits, meta_bg, bigalloc, casefold, inodes 128 o, ext3, ext2) | 494 entrées par variante, **0 écart** (contenu, ns, dates avant 1970 et 2040, propriétaires, modes, xattrs, ACL, liens, creux) ; `e2fsck -fn` propre |
| Partitions | images GPT et MBR à deux partitions | volumes trouvés ; sélection ambiguë refusée |
| FAT12/16/32 | images mtools | **0 écart** (seule différence : mtools tronque les emoji hors BMP à l'écriture, limite de l'outil) |
| exFAT | images écrites par le pilote noyau Linux | 179 entrées, **0 écart** à 10 ms ; copie exFAT → hôte identique |
| NTFS | images ntfs-3g ; manifeste de référence produit **par ntfs-3g** | 194 entrées, **0 écart** : liens Interix, FIFO, liens physiques, ADS ↔ xattrs `user.*`, creux, noms hostiles, dates à 100 ns |
| NTFS (LZNT1, creux, casse) | images ntfs-3g avec répertoire compressé ; `ntfsinfo` ; lowntfs-3g | contenu = vue disque de ntfs-3g (45/45 fichiers), plages = `ntfsinfo`, 232 recherches insensibles à la casse identiques |
| APFS | image **écrite par macOS** (dfvfs, sha256 épinglé) et images synthétiques ; oracle libfsapfs | 10 entrées / 123 champs, **0 écart** ; synthétiques 2 × 20 entrées / 253 champs, 0 écart ; volume chiffré refusé ; **volume réel macOS (SSD) : 554 802 entrées, 99,6 GiB hachés, 0 écart**, dont 4 261 fichiers decmpfs |
| HFS+/HFSX | hybride xorriso, mkfs.hfsplus, images dfvfs (dont APM) ; hfsfuse et Sleuth Kit | 6 303 entrées, **0 écart** |
| Btrfs | 11 variantes `mkfs.btrfs --rootdir` (xxhash/sha256/blake2, nœuds 4k/64k, zlib/lzo/zstd, DUP, mixte, sous-volumes) ; `btrfs restore` | 194 entrées × 11, **0 écart** ; `btrfs check` propre |
| XFS | 8 variantes `mkfs.xfs -p` (v4/v5, blocs 512 o–64 KiB) ; `xfs_db rdump`, `getfattr` | 3 566 entrées × 8, **0 écart** ; 309 xattrs |
| Btrfs multi-périphériques | `mkfs.btrfs -d raid1/raid10/raid0/raid1c3/single/raid5` sur 2–4 images jetables peuplées par le noyau ; montage noyau `ro` (et `subvol=`) | 4 684 entrées, **0 écart** ; lecture dégradée = vue noyau ; copies abîmées → bonne donnée ou erreur listant chaque copie ; RAID5/6 refusé |
| XFS temps réel | 9 variantes (classique, v4, groupes temps réel, zoned) écrites par le noyau dans un invité QEMU jetable ; montage `ro,rtdev=`, `xfs_db -R rdump` | 604 entrées × 9, **0 écart** ; sans l'image temps réel : refus explicite des seuls fichiers temps réel |
| ZFS (détection) | pools `ztest` (OpenZFS 2.4.5) ; `zdb -l -u`, `zdb -e -u` | 791 champs, **0 écart** ; uberblock retenu = celui de l'import (6/6) |
| ReFS (détection) | 9 volumes écrits par Windows (corpus forefst, CC BY 4.0) | version et cluster = manifeste ; somme d'en-tête correcte ; **sans oracle logiciel indépendant** |
| Reprise après arrêt brutal | `fsbridge copy` tué par SIGKILL (13 sur l'hôte, 16 en conteneur), puis `resume` | arbre identique (`rsync -c`, `diff -r`), `verify` 0 ; l'ancien code refusait la reprise |
| Copie rapide hôte | `--fast-copy auto|reflink` sur tmpfs/ext4/Btrfs (images jetables) ; `cp --reflink`, `sha256sum`, `filefrag` | 20 copies identiques ; clones exactement là où `cp --reflink=always` réussit ; XFS non testé localement |
| FAT/exFAT : casse et fuseau | pilotes noyau vfat/exfat (lecture seule), mtools, fsck.exfat ; 43 noms Unicode, tables up-case modifiées | exFAT 43/43 et 1 422/1 422 variantes de casse (689 caractères) identiques au noyau ; noms à point/espace final : 26 recherches, comportement noyau documenté, 9 écarts voulus ; FAT : chaque écart dans une liste vérifiée ; 210 dates identiques avec `time_offset=` |
| decmpfs (APFS, HFS+) | compresseurs indépendants (zlib, lzfse d'Apple) ; libfsapfs, libfshfs, hfsfuse | 41 + 40 fichiers identiques à l'original ; écarts des oracles tous expliqués par leur source ; **images synthétiques seulement** |
| NTFS sécurité | `initialized_size` abaissé dans une copie d'image | zéros au-delà (et le test échoue bien si la protection est retirée) |
| Transfert | 8 scénarios (`tests/transfer.rs`) | copie complète conforme ; dry-run sans écriture ; collisions jamais écrasées ; `strict` refuse ; noms Windows + sidecar + restauration ; reprise après annulation au bon octet ; secteurs défectueux → un seul fichier en échec ; déconnexion → Partial/Cancelled ; corruption silencieuse détectée (BLAKE3 et SHA-256) |
| CLI | `tests/cli.rs` | probe, ls, cat, hash (= `sha256sum`), copy → verify (0), altération → verify (3), refus (2), usage (64), introuvable (10), traversée de chemin refusée |
| Montage FUSE | `tests/mount.rs` + essais manuels | `ro,nosuid,nodev,noexec` vérifiés ; arborescence montée = lecture directe (395 et 243 entrées, 0 écart) ; écriture → EROFS ; exécution refusée |
| Fuzz | proptest + mutation dirigée | plus de 50 000 images mutées (ext4, FAT12, exFAT, NTFS) puis 100 000 (APFS) et des milliers par lecteur (HFS+, Btrfs, XFS, NTFS LZNT1) : **0 panique échappée** après correctifs |
| CI GitHub | `.github/workflows/ci.yml` sur `devutils-org/fsbridge` | lint, deny, tests Linux, **tests natifs macOS et Windows**, labo étranger, compilation croisée : tout au vert |
| Qualité | `cargo fmt --check`, `cargo clippy -D warnings`, `cargo deny check` | propres |

Total `cargo test --workspace` : 246 tests réussis, 0 échec, 25 ignorés
(laboratoires Docker lancés séparément : tous réussis). Les « tests » proptest
représentent chacun des centaines de cas.

### Émulé / compilé seulement

| Cible | État |
|---|---|
| Linux aarch64 (musl) | **émulé** sous qemu-user : copie ext4 (395/395) et NTFS (243/243), `verify` 318/318 |
| Windows x86_64 | **testé en natif** par la CI (`windows-latest`) : suite complète au vert ; aussi émulé sous Wine 11.21 (destination vue comme NTFS, noms réservés traduits, `verify` 318/318) |
| macOS | **testé en natif** par la CI (`macos-latest`) : suite complète au vert ; montage macFUSE non testé |
| Linux aarch64 (gnu), x86_64 (musl) | construits, non exécutés (sauf musl x86_64 dans les conteneurs du labo) |

**Disque réel** (SSD USB du propriétaire, lecture seule) : APFS écrit par macOS
(554 802 entrées, contre libfsapfs), FAT32 (617), ext4 (33, 110 Go) et Btrfs
(738 977 entrées, 150 Go, contre le pilote du noyau) : **0 écart** sur le
contenu (SHA-256) et les métadonnées comparables.

## 3. Ce qui ne fonctionne pas ou partiellement

- **APFS** (P1) : lecture des volumes non chiffrés ; decmpfs validé sur
  images synthétiques et sur 4 261 fichiers compressés d'un vrai volume macOS ; chiffrement, volumes scellés et instantanés refusés ou ignorés. Un vrai volume macOS
  (554 802 entrées) concorde à 100 % avec libfsapfs ; les liens physiques et
  les creux restent validés seulement sur des images synthétiques (le volume
  réel n'en contient pas).
- **HFS+** : decmpfs décodé (images synthétiques seulement ; types 5, 13/14
  refusés) ; liens physiques de répertoires (Time Machine)
  dupliqués à la copie ; pas d'image macOS au-delà de dfvfs.
- **Btrfs** : RAID5/6 refusé (pas de reconstruction par parité) ;
  multi-périphériques validé sur images seulement.
- **XFS** : `zone_gaps` refusé ; en format temps réel classique, une mauvaise
  image temps réel de bonne taille n'est pas détectable (avertissement) ;
  journal jamais rejoué.
- **ZFS, ReFS (P3)** : détection seule ; ReFS sans oracle logiciel
  indépendant, sommes des blocs de métadonnées non vérifiées ; ZFS sans pool
  `zpool create` noyau.
- **Reprise** : garantie contre la mort du processus ; contre une coupure de
  courant, seul `strict` ordonne journal puis renommage (non essayé).
- **Écriture vers un FS étranger** : non implémentée, par conception (ADR 0001).
- **NTFS** : EFS, WOF/CompactOS, reparse dedup/cloud refusés ; ACL Windows
  non traduites.
- **ext4** : contenu fscrypt refusé ; casefold en recherche exacte.
- **FAT** : heure locale lue comme UTC sauf `--fat-utc-offset` ; repli de
  casse et noms à point/espace final vérifiés face aux pilotes Linux, pas
  face à Windows.
- **Montage** : macOS non testé, Windows (WinFsp/Dokan) non implémenté.
- **`scan`** : Linux seulement.
- **cargo-fuzz** : non utilisé (chaîne nightly absente) ; remplacé par un
  fuzz par mutation sans dépendance.

Liste complète : `docs/limitations.md`.

## 4. Performances mesurées

`benchmarks/results/20261218T085711Z` (3 répétitions, médiane, `sync` de la
destination inclus, cache source évincé, `cp` sans reflink) :

| Scénario | cp | rsync | fsbridge fast | fsbridge verified (défaut) |
|---|---|---|---|---|
| 4 × 1 GiB | 2,61 s (1 571 MiB/s) | 4,93 s | 1,81 s (2 268 MiB/s) | 1,99 s (2 058 MiB/s) |
| 20 000 × 4 KiB | 2,47 s | 1,74 s | 1,95 s | 2,43 s (1,74 s avec `-j16`) |
| image ext4 4 GiB → hôte | `debugfs rdump` 9,44 s | — | 3,37 s | 3,60 s |

Interprétation (détails dans `benchmarks/README.md`) :
- l'avance sur `cp` pour les gros fichiers vient **uniquement** du
  parallélisme (4 fichiers à la fois) ; en `-j 1` fsbridge est au niveau de
  `cp` (2,85 s). Le parallélisme coûte du CPU noyau (7 s contre 1,3 s) —
  mesuré, pas supposé ;
- la vérification complète (hachage + relecture) coûte ≈ 10 % ;
- extraction d'image ext4 2,8× plus rapide que `debugfs rdump`, avec intégrité ;
- mémoire : 20 MiB pour les gros fichiers ; pour un million de fichiers
  vides, pic de 169 MiB en copie (2,3 GiB avant le plan en flux), 142 MiB en
  simulation, 320 MiB en reprise (3 GiB avant) — une mesure par scénario ;
- non mesuré : supports lents (USB/HDD), reprise, autres FS de destination,
  macOS/Windows.

## 5. Défauts trouvés pendant le travail (et corrigés)

| Défaut | Trouvé par | Correction |
|---|---|---|
| ext4 bigalloc : mauvais emplacement de la table des descripteurs | oracle `mke2fs` | calcul fondé sur la taille de bloc |
| clés de journal avec perte pour les noms non UTF-8 (`verify` échouait) | test CLI | clés hexadécimales |
| reprise : curseur d'écriture mal initialisé | test de reprise | corrigé |
| exFAT : débordement `VolumeLength × secteur` (panique) | proptest | arithmétique contrôlée |
| crate `ntfs` : lecture au-delà de `initialized_size` (**fuite de données périmées**) | audit du code | relecture de l'en-tête brut, zéros, fail-closed + test de mutation |
| crate `ntfs` : paniques sur structures hostiles | fuzz par mutation | `catch_unwind` → erreur `corrupt` |
| FAT : noms 8.3 OEM décodés en Latin-1 | oracle mtools | page de code 437 |
| NTFS : liens/FIFO Interix (ntfs-3g) vus comme fichiers | oracle ntfs-3g | prise en charge Interix |
| compilation Windows des tests / du testkit | compilation croisée | portage et `cfg(unix)` |
| un fichier de l'hôte sans `:` (`fsbridge stat notes.txt`) était pris pour une image disque | enquête sur la CI | image seulement si table de partitions ou signature |
| `restore-metadata` : xattrs ignorés sans erreur quand la destination ne les gère pas | enquête sur la CI | comptés comme échecs |
| test d'horodatage supposant 1 ns (Windows : 100 ns) ; aide de test réservée à Linux | CI native Windows / macOS | corrigés |
| image `macos-14` retirée par GitHub ; miroirs Zig en échec | CI | `macos-latest` ; Zig depuis PyPI |
| `ruzstd` 0.8 (zstd Btrfs) : bombe de décompression, RUSTSEC-2026-0344 ; l'agent avait aussi déclaré à tort « aucune nouvelle dépendance » | `cargo deny` à l'intégration | `ruzstd` 0.9.1 ; labo zstd revérifié (0 écart) |
| `--fat-utc-offset` : panique sur certaines entrées non ASCII ; `i32::MIN` passait la borne ; décalage non inscrit au journal | revue adversariale | corrigés, testés |
| reprise : une écriture du fichier de débordement en échec décalait tous les enregistrements suivants | revue de l'agent | octets rejetés, test d'injection de faute |
| decmpfs : amplification mémoire (256 fichiers × 16 MiB en cache) | revue adversariale | cache borné à 64 KiB par fichier |
| 10 défauts majeurs dans les 4 nouveaux lecteurs et NTFS (débordements, boucles, données périmées, contrôles manquants) | revue adversariale par agent | corrigés avec un test qui échouait avant |
| reprise après arrêt brutal refusée (lignes `done` restées dans un tampon, entrées en place traitées comme collisions) ; fifos non journalisées ; erreurs d'écriture du journal ignorées | test SIGKILL | enregistrement `started`, écriture non tamponnée, revérification à la reprise, fin déchirée tolérée |
| la sonde de capacités du lecteur hôte créait des fichiers dans la **source** (et le dry-run dans le parent de la destination) | test de reprise | sonde en lecture seule ; test de non-régression |
| Btrfs : un sous-volume imbriqué apparaissait plein dans un instantané | oracle noyau | répertoire vide, comme le noyau |

## 6. Décisions principales

ADR complètes dans `docs/adr/` :
0001 lecture seule des FS étrangers · 0002 API synchrone + threads bornés ·
0003 lecteur ext4 maison · 0004 NTFS via `ntfs` + correctifs + confinement ·
0005 APFS en détection seule faute d'oracle (remplacée en partie par 0010) · 0006 journal JSONL et reprise
vérifiée · 0007 politiques de métadonnées et sidecar · 0008 montage FUSE
optionnel ro/nosuid/nodev · 0009 validation par oracles indépendants ·
0010 lecteurs APFS/HFS+/Btrfs/XFS écrits dans le projet.

Décisions du propriétaire : projet open source sous `MIT OR Apache-2.0`
(fichiers ajoutés) ; dépôt public `devutils-org/fsbridge`. Signalements en
amont validés par le propriétaire, chacun reproduit sans FSBridge puis
contre-vérifié :

| Défaut | Statut |
|---|---|
| btrfs-progs : `mkfs --rootdir` sous musl ignore tout au-delà de 32 niveaux | issue kdave/btrfs-progs#1251 |
| crate `ntfs` : paniques sur structures hostiles | déjà corrigé par la PR #42 (non fusionnée) : commentaire de confirmation |
| crate `ntfs` : `initialized_size` ignoré | nouveau ; courriel privé au mainteneur avec correctif envoyé le 2026-12-18 par le propriétaire |
| xfsprogs : `xfs_db rdump` écrit en zéros les xattrs distantes | nouveau ; correctif envoyé sur linux-xfs le 2026-12-18 par le propriétaire |
| ntfs-3g : écriture compressée | déjà signalé (#242), corrigé en 2026.12.17 : rien à envoyer |

## 7. Respect des contraintes

| Contrainte | Comment elle a été respectée |
|---|---|
| Ne jamais formater/repartitionner/modifier les disques de l'utilisateur | aucun périphérique de l'hôte n'a été ouvert en écriture ; `scan` n'ouvre rien ; toutes les images sont des fichiers jetables (scratchpad, `tempfile`, `benchmarks/work`) |
| Pas de montage en écriture d'une partition réelle | aucun montage de partition réelle ; montages FUSE uniquement d'images de test, toujours `ro` |
| Opérations destructives sur images jetables uniquement | oui ; l'image exFAT est peuplée par le pilote noyau **dans un conteneur Docker `--privileged`** (nécessaire pour attacher une boucle à ce fichier image) — c'est le seul usage de privilèges élevés, documenté dans le script |
| Pas de modification du chargeur d'amorçage ni de la sécurité de l'OS | aucune ; `sudo` n'a jamais été utilisé ; pas de module noyau chargé, pas de binfmt enregistré (émulateurs lancés comme programmes dans des conteneurs) |
| Pas de publication distante sans autorisation | push seulement après ton accord (dépôt transféré à `devutils-org` et rendu public à ta demande) ; aucune release ; `publish = false` sur toutes les crates |
| Ne pas masquer erreurs/limites/résultats négatifs | `docs/limitations.md`, capacités `partial` avec raison, résultats bruts des benchmarks (y compris l'anomalie `--no-journal` non expliquée et le coût CPU) |
| Ne pas contourner les restrictions | aucune |
| Pas d'écriture expérimentale sur disque physique par défaut | il n'existe aucune écriture vers un FS étranger |
| Pas de rejeu de journal sur un support en lecture seule | jamais rejoué (ext4, NTFS, exFAT) ; avertissement affiché |
| Pas d'application automatique de permissions sensibles d'un manifeste non fiable | `restore-metadata` sûr par défaut, `--trust` explicite |

Modifications de l'environnement de l'utilisateur, pour transparence :
ajout de la cible Rust `x86_64-pc-windows-gnu` (dans `~/.rustup`),
téléchargement de crates dans `~/.cargo`, paquets Alpine installés dans des
conteneurs éphémères ; `benchmarks/work/` supprimé après les mesures ;
images de test APFS téléchargées dans `fixtures/generated/` (ignoré par git).

## 8. Travail restant (par priorité)

1. Laboratoire macOS : images APFS (liens physiques, creux) et HFS+
   écrites par macOS ; decmpfs APFS est déjà validé sur un vrai volume.
2. Essais manuels sur un vrai Windows et un vrai Mac (copie depuis de vraies
   clés/disques en lecture seule) ; `scan` macOS/Windows.
3. Recherche indexée dans le lecteur hôte ; essai de coupure de courant
   réelle (machine virtuelle) pour `strict`.
4. Btrfs RAID5/6 ; validation multi-périphériques et XFS temps réel sur
   disques réels ; copie rapide Windows (ReFS/Dev Drive).
5. Suivre les signalements en amont (section 6).
6. Montage macOS/Windows.
7. Écriture FAT/exFAT vers images jetables, validée par `fsck`, jamais par
   défaut sur un disque physique.

## 9. Reproduire

```console
$ cargo test --workspace                       # 146 tests (e2fsprogs, sfdisk, FUSE)
$ scripts/fetch-apfs-fixtures.sh --oracle      # images APFS dfvfs (sha256 épinglés)
$ scripts/lab.sh                               # + tous les laboratoires Docker + fuzz court
$ scripts/cross.sh <image-ext4>                # matrice de compilation + émulation
$ benchmarks/run.sh 3 4 1024 20000             # ≈ 10 min, ≈ 13 GiB d'espace temporaire
```
