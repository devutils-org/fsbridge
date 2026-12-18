# FSBridge — Rapport final

*Date : 2026-12-18 · Révision : voir `git log` · Machine : Linux 7.3.7 x86_64,
Ryzen 9 3900X, 62 GiB, NVMe btrfs.*

Ce rapport distingue toujours **testé** (exécuté ici, résultat observé),
**émulé** (exécuté sous qemu-user ou Wine), **compilé** (sans exécution) et
**non fait**.

## 1. Résumé

FSBridge est un espace de travail Rust de 15 crates (≈ 16 000 lignes) qui :

- lit **ext2/3/4, FAT12/16/32, exFAT et NTFS** depuis des images ou
  périphériques, sans montage, en lecture seule stricte ;
- détecte en plus APFS, HFS+, Btrfs, XFS, ZFS, ReFS, LUKS, BitLocker, LVM2,
  squashfs, ISO9660, swap (sans les lire) ;
- découvre les tables MBR (avec EBR) et GPT ;
- copie vers le système de fichiers de l'hôte avec : concurrence bornée en
  mémoire, BLAKE3/SHA-256, trois niveaux de vérification, journal et reprise
  vérifiée par hash, annulation, dry-run, limitation de débit, contrôle
  d'espace, gestion des fichiers creux, des liens physiques et symboliques,
  traduction des noms et des métadonnées (strict/compatible/preserve) avec
  manifeste restaurable, sans jamais écraser ni supprimer la source ;
- expose optionnellement une image en **montage FUSE lecture seule** ;
- fournit une CLI complète (JSON, codes de sortie stables, journaux
  structurés, complétions) ;
- est accompagné d'un laboratoire reproductible fondé sur des **oracles
  indépendants**, d'un fuzzing par mutation, de mesures de performance avec
  résultats bruts, de `cargo deny`, d'un fichier de CI et de 9 ADR.

## 2. Ce qui fonctionne réellement (testé)

| Domaine | Preuve | Résultat |
|---|---|---|
| ext2/3/4 | 11 variantes `mke2fs` (blocs 1k/4k, htree, inline_data, sans metadata_csum/64 bits, meta_bg, bigalloc, casefold, inodes 128 o, ext3, ext2) | 494 entrées par variante, **0 écart** (contenu, ns, dates avant 1970 et 2040, propriétaires, modes, xattrs, ACL, liens, creux) ; `e2fsck -fn` propre |
| Partitions | images GPT et MBR à deux partitions | volumes trouvés ; sélection ambiguë refusée |
| FAT12/16/32 | images mtools | **0 écart** (seule différence : mtools tronque les emoji hors BMP à l'écriture, limite de l'outil) |
| exFAT | images écrites par le pilote noyau Linux | 179 entrées, **0 écart** à 10 ms ; copie exFAT → hôte identique |
| NTFS | images ntfs-3g ; manifeste de référence produit **par ntfs-3g** | 194 entrées, **0 écart** : liens Interix, FIFO, liens physiques, ADS ↔ xattrs `user.*`, creux, noms hostiles, dates à 100 ns |
| NTFS sécurité | `initialized_size` abaissé dans une copie d'image | zéros au-delà (et le test échoue bien si la protection est retirée) |
| Transfert | 8 scénarios (`tests/transfer.rs`) | copie complète conforme ; dry-run sans écriture ; collisions jamais écrasées ; `strict` refuse ; noms Windows + sidecar + restauration ; reprise après annulation au bon octet ; secteurs défectueux → un seul fichier en échec ; déconnexion → Partial/Cancelled ; corruption silencieuse détectée (BLAKE3 et SHA-256) |
| CLI | `tests/cli.rs` | probe, ls, cat, hash (= `sha256sum`), copy → verify (0), altération → verify (3), refus (2), usage (64), introuvable (10), traversée de chemin refusée |
| Montage FUSE | `tests/mount.rs` + essais manuels | `ro,nosuid,nodev,noexec` vérifiés ; arborescence montée = lecture directe (395 et 243 entrées, 0 écart) ; écriture → EROFS ; exécution refusée |
| Fuzz | proptest + mutation dirigée | plus de 50 000 images mutées (ext4, FAT12, exFAT, NTFS) : **0 panique échappée** après correctifs |
| Qualité | `cargo fmt --check`, `cargo clippy -D warnings`, `cargo deny check` | propres |

Total `cargo test --workspace` : 40 tests réussis, 0 échec (+ 1 test de
laboratoire Docker lancé séparément : réussi). Les « tests » proptest
représentent chacun des centaines de cas.

### Émulé / compilé seulement

| Cible | État |
|---|---|
| Linux aarch64 (musl) | **émulé** sous qemu-user : copie ext4 (395/395) et NTFS (243/243), `verify` 318/318 |
| Windows x86_64 (gnu) | construit ; **émulé** sous Wine 11.21 : destination vue comme NTFS, noms réservés traduits, collision refusée puis renommée, sidecar, `verify` 318/318. Wine n'est pas Windows. |
| macOS x86_64 / aarch64 | tout le code Rust **compile** ; l'édition de liens échoue faute de SDK Apple (`libobjc`, `Foundation`) ; **rien n'a été exécuté** |
| Linux aarch64 (gnu), x86_64 (musl) | construits, non exécutés (sauf musl x86_64 dans les conteneurs du labo) |

## 3. Ce qui ne fonctionne pas ou partiellement

- **APFS** (P1) : détection seule. Blocage : impossible ici de produire des
  images APFS peuplées sans macOS ni module noyau tiers ; je n'ai pas voulu
  exposer un lecteur non validé (ADR 0005).
- **HFS+, Btrfs, XFS (P2), ZFS, ReFS (P3)** : détection seule.
- **Écriture vers un FS étranger** : non implémentée, par conception (ADR 0001).
- **NTFS** : pas de LZNT1, d'EFS, de reparse dedup/cloud (refus explicites) ;
  ACL Windows non traduites ; creux copiés denses ; recherche sensible à la casse.
- **ext4** : contenu fscrypt refusé ; casefold en recherche exacte.
- **FAT** : heure locale lue comme UTC.
- **Montage** : macOS non testé, Windows (WinFsp/Dokan) non implémenté.
- **`scan`** : Linux seulement.
- **CI** : fichier écrit et validé syntaxiquement, **jamais exécuté** sur GitHub
  (pas de push autorisé).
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
- mémoire : 20 MiB pour les gros fichiers ; ≈ 3 KiB par entrée planifiée
  (65–110 MiB pour 20 000 fichiers) ;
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

## 6. Décisions principales

ADR complètes dans `docs/adr/` :
0001 lecture seule des FS étrangers · 0002 API synchrone + threads bornés ·
0003 lecteur ext4 maison · 0004 NTFS via `ntfs` + correctifs + confinement ·
0005 APFS en détection seule faute d'oracle · 0006 journal JSONL et reprise
vérifiée · 0007 politiques de métadonnées et sidecar · 0008 montage FUSE
optionnel ro/nosuid/nodev · 0009 validation par oracles indépendants.

Décisions laissées au propriétaire : la licence (`MIT OR Apache-2.0` déclarée,
fichiers non ajoutés) ; le signalement en amont des défauts de la crate `ntfs`
(publication externe non autorisée sans accord).

## 7. Respect des contraintes

| Contrainte | Comment elle a été respectée |
|---|---|
| Ne jamais formater/repartitionner/modifier les disques de l'utilisateur | aucun périphérique de l'hôte n'a été ouvert en écriture ; `scan` n'ouvre rien ; toutes les images sont des fichiers jetables (scratchpad, `tempfile`, `benchmarks/work`) |
| Pas de montage en écriture d'une partition réelle | aucun montage de partition réelle ; montages FUSE uniquement d'images de test, toujours `ro` |
| Opérations destructives sur images jetables uniquement | oui ; l'image exFAT est peuplée par le pilote noyau **dans un conteneur Docker `--privileged`** (nécessaire pour attacher une boucle à ce fichier image) — c'est le seul usage de privilèges élevés, documenté dans le script |
| Pas de modification du chargeur d'amorçage ni de la sécurité de l'OS | aucune ; `sudo` n'a jamais été utilisé ; pas de module noyau chargé, pas de binfmt enregistré (émulateurs lancés comme programmes dans des conteneurs) |
| Pas de publication distante | aucun push ; `publish = false` sur toutes les crates ; commits locaux seulement |
| Ne pas masquer erreurs/limites/résultats négatifs | `docs/limitations.md`, capacités `partial` avec raison, résultats bruts des benchmarks (y compris l'anomalie `--no-journal` non expliquée et le coût CPU) |
| Ne pas contourner les restrictions | aucune |
| Pas d'écriture expérimentale sur disque physique par défaut | il n'existe aucune écriture vers un FS étranger |
| Pas de rejeu de journal sur un support en lecture seule | jamais rejoué (ext4, NTFS, exFAT) ; avertissement affiché |
| Pas d'application automatique de permissions sensibles d'un manifeste non fiable | `restore-metadata` sûr par défaut, `--trust` explicite |

Modifications de l'environnement de l'utilisateur, pour transparence :
ajout de la cible Rust `x86_64-pc-windows-gnu` (dans `~/.rustup`),
téléchargement de crates dans `~/.cargo`, paquets Alpine installés dans des
conteneurs éphémères, fichiers sous `benchmarks/work/` (ignorés par git,
≈ 13 GiB, supprimables).

## 8. Travail restant (par priorité)

1. APFS en lecture avec un laboratoire macOS (images + manifestes de référence).
2. Exécuter la CI sur GitHub (Linux, macOS, Windows natifs) une fois le dépôt
   publié avec autorisation ; valider `platform.rs` Windows sur un vrai Windows.
3. NTFS : copie creuse, LZNT1, up-case ; signaler les défauts de `ntfs` en amont.
4. Plan de transfert en flux pour les arbres de plusieurs millions d'entrées.
5. HFS+, puis Btrfs/XFS (P2) avec leurs outils comme oracles.
6. Montage macOS/Windows ; `scan` macOS/Windows.
7. Écriture FAT/exFAT vers images jetables, validée par `fsck`, jamais par
   défaut sur un disque physique.

## 9. Reproduire

```console
$ cargo test --workspace                       # 40 tests (e2fsprogs, sfdisk, FUSE)
$ scripts/lab.sh                               # + FAT/exFAT/NTFS (Docker) + fuzz court
$ scripts/cross.sh <image-ext4>                # matrice de compilation + émulation
$ benchmarks/run.sh 3 4 1024 20000             # ≈ 10 min, ≈ 13 GiB d'espace temporaire
```
