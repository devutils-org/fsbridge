# Limites connues

Ce document liste ce qui **ne fonctionne pas**, fonctionne partiellement ou
n'a pas été testé. Il fait partie du contrat : une limite absente d'ici et
constatée en pratique est un bug.

## Systèmes de fichiers

- **Écriture vers un FS étranger** : non implémentée (tous les systèmes
  étrangers sont en lecture seule). `copy` vers une image est refusé.
- **ZFS, ReFS** : détection seule (ADR 0005).
- **ext4** : contenu des fichiers fscrypt refusé (noms chiffrés non
  déchiffrés) ; compression, `journal_dev`, `dirdata` refusés ; casefold :
  recherche exacte seulement ; le journal n'est jamais rejoué (un volume
  `needs_recovery` peut être en retard sur son journal : avertissement).
- **FAT** : les dates sont en heure locale sans fuseau, lues comme UTC par
  défaut ; `--fat-utc-offset ±HH:MM` (au plus ±24:00) fixe le fuseau (il
  s'applique aussi aux dates exFAT sans décalage enregistré) et est inscrit
  dans le journal : `resume`/`verify` le réutilisent, une valeur différente est
  refusée. Recherche insensible à la casse : noms longs repliés avec la table
  up-case recommandée par la spécification exFAT (supposée proche de Windows,
  non vérifiée sur Windows ; Linux vfat en `iocharset=ascii` ne replie que
  l'ASCII, mtools suit les règles de la libc) ; alias 8.3 reconnus ; noms
  ambigus (plusieurs entrées égales à la casse près) refusés ; le point final
  n'est pas retiré (Linux le retire). Les noms courts 8.3 sans nom long sont décodés en page de code 437 ; pas de
  propriétaire ni de mode (le bit DOS lecture seule retire les droits
  d'écriture à la destination).
- **exFAT** : recherche insensible à la casse avec la table up-case du volume
  (somme de contrôle, correspondances obligatoires et couverture vérifiées ;
  NameHash vérifié, une incohérence est signalée corrompue). Si la table est
  inutilisable : avertissement, repli ASCII seulement, les autres variantes
  sont refusées (Linux utilise sa table intégrée).
- **NTFS** : LZNT1 décompressé (unités de 16 clusters, clusters ≤ 4 KiB) ;
  WOF/CompactOS (XPRESS/LZX), fichiers EFS et points d'analyse inconnus
  (déduplication, OneDrive…) refusés ; descripteurs de sécurité (ACL Windows)
  non traduits ; `$EA` (métadonnées WSL) non lus ; `$LogFile` jamais rejoué.
  Une liste de runs qui ne couvre pas la longueur de données valide est
  signalée corrompue (et non lue comme un creux). Recherche insensible à la
  casse via la table `$UpCase` ; `ls` rend les noms exacts.
- **APFS** : volume 0 par défaut (les autres signalés) ; volumes chiffrés
  (FileVault), scellés (volume système signé), Fusion, rotation de clé
  refusés ; fichiers « dataless » (iCloud) refusés ; decmpfs décodé (voir
  HFS+ ci-dessous) ;
  instantanés ignorés ; recherche par nom exacte (pas de repli casse /
  normalisation) ; plafonds : 64 MiB de valeurs xattr par inode. **Seul
  oracle écrit par macOS : 10 entrées** ; arbres multi-niveaux, liens
  physiques, creux et noms non hachés validés seulement sur images
  synthétiques contrôlées par libfsapfs.
- **decmpfs (APFS et HFS+)** : types 1, 3/4 (zlib), 7/8 (LZVN), 9/10 (blocs
  stockés), 11/12 (LZFSE) décodés par des décodeurs maison sans `unsafe` ;
  types 5 (creux), 13/14 (LZBITMAP) et inconnus refusés ; un fichier compressé
  qui a aussi des données dans sa branche de données est refusé ; liens
  symboliques HFS+ compressés refusés. Le marqueur « bloc stocké » de LZFSE
  est incertain (0xFF pour libfsapfs/libfshfs, 0x06 pour hfsfuse) : les deux
  sont acceptés. **Validé seulement sur des images synthétiques** : aucune
  image publique écrite par macOS ne contient de fichier compressé. Un fichier
  ouvert garde au plus 64 KiB de données décodées en cache ; un fichier en
  ligne de plus de 64 KiB est redécodé à chaque lecture.
- **HFS+/HFSX** : journal jamais rejoué ; HFS standard
  refusé ; ACL exposées en xattr brutes ; liens physiques de répertoires (Time
  Machine) : chaque chemin devient un répertoire distinct (contenu dupliqué à
  la copie) ; xattr ≤ 64 MiB par valeur ; aucune image écrite par macOS au-delà
  de celles de dfvfs.
- **Btrfs** : profils SINGLE, DUP, RAID1/RAID1C3/RAID1C4, RAID0 et RAID10,
  sur un ou plusieurs périphériques (`--btrfs-device`, membres reconnus par
  fsid/devid/uuid de périphérique, dans n'importe quel ordre). **RAID5/RAID6
  refusés** : l'arborescence reste listable si les métadonnées sont en RAID1,
  mais toute lecture d'un bloc RAID5/6 échoue (`unsupported`) ; aucune
  reconstruction par parité. Membre absent : accepté (avertissement
  « degraded ») seulement si chaque chunk garde une copie complète, sinon
  refus explicite (`not_found`, devid et chunk cités). Un membre de génération
  plus ancienne (périmé) est écarté, jamais mélangé. Copie défectueuse
  (somme de contrôle, E/S, périphérique absent) : l'autre copie est lue,
  secteur par secteur pour les données ; le nombre de replis est signalé dans
  `info` ; rien n'est réparé (lecture seule, faire un `btrfs scrub`).
  extent-tree-v2, zoned, raid-stripe-tree refusés ; journal (tree log)
  jamais rejoué ; sous-volume par défaut lu, un autre sous-volume ou
  instantané au choix (`--btrfs-subvol` id ou chemin, `fsbridge subvolumes`) ;
  les sous-volumes imbriqués apparaissent comme répertoires ; dans un
  instantané, un sous-volume imbriqué de la source apparaît, comme dans le
  noyau, en répertoire vide (date : celle du répertoire parent, le noyau met
  l'heure courante) ; secteurs sans somme de contrôle refusés sauf inodes
  `NODATASUM`. Volumes multi-périphériques validés seulement sur images
  jetables peuplées par le noyau Linux (pas de disques réels, pas de volume
  ayant subi `btrfs replace`/`balance` en cours). `--btrfs-device` ne prend
  que des chemins de fichiers ou de périphériques (pas la syntaxe `img@N`).
  Les options `--btrfs-*` s'appliquent à toutes les images d'une commande :
  `compare` de deux images différentes avec `--btrfs-device` échoue (comparer
  deux sous-volumes d'une même image se fait sans option, par leurs chemins). Les images de test
  `mkfs.btrfs --rootdir` (btrfs-progs 7.3) **tronquent silencieusement
  l'arborescence au-delà de 31 niveaux** : limite de l'outil, confirmée par
  `dump-tree`, pas du lecteur.
- **XFS** : journal jamais rejoué (journal sale signalé par un
  avertissement ; journal externe non vérifié) ; fichiers du périphérique
  temps réel refusés ; fichiers au format LOCAL signalés corrompus. Les
  oracles de journal sale, d'ACL et de liens symboliques sur deux blocs sont
  des images éditées octet par octet (aucun montage XFS possible ici).
- **Volumes chiffrés** (LUKS, BitLocker, FileVault) : détectés, non ouverts.

## Transfert

- Pas de déplacement (la source n'est jamais supprimée) : voulu.
- Hôte → hôte : pas de `copy_file_range` ni de reflink ; les données passent
  par le hachage (voir les mesures dans `benchmarks/`).
- Le niveau `fast` ne détecte **pas** une corruption silencieuse de la
  destination (seules les tailles et erreurs d'E/S sont contrôlées) : testé et
  documenté. Utiliser `verified` (défaut) ou `strict`.
- La relecture `verified` peut être servie par le cache de pages : elle
  vérifie le chemin écriture → lecture du noyau, pas le support physique.
  `strict` fait un `fsync` et demande l'éviction du cache avant relecture
  (`posix_fadvise`), sans garantie absolue selon le FS.
- `btime` n'est pas réglable sur Linux (rapporté en `Info`).
- Sans `renameat2` (anciens noyaux, certains FS réseau), le renommage sans
  écrasement retombe sur `link`+`unlink`, puis sur un contrôle d'existence +
  `rename` qui a une fenêtre de course (rapportée dans les notes).
- Propriétaire : appliqué seulement en root avec `--preserve-owner`.
- **Mémoire des très grands arbres** : plan et résultats sont des
  enregistrements compacts ; au-delà de 64 MiB chacun (`--spill-threshold-mib`),
  ils débordent dans `<répertoire d'état>/spill` (fichier supprimé dès sa
  création et en 0600 sous Unix, supprimé à la fermeture sous Windows ; il
  contient chemins source et métadonnées). Mesuré : 169 MiB de pic pour une
  copie d'un million d'entrées (2,3 GiB avant). Restent proportionnels au
  nombre d'entrées : les clés de collision du plus large répertoire en cours
  (≈ 160 o par entrée d'un répertoire plat), la table de nœuds du lecteur
  (≈ 60–75 o par nœud pour l'hôte), l'ensemble des entrées déjà faites lors
  d'une reprise (≈ 100 o par entrée), la liste des blocages d'un plan refusé,
  et `verify`, qui charge encore tout le journal en mémoire.
- **Reprise après un arrêt brutal** (SIGKILL, ou SIGINT qui n'annule pas
  proprement) : un fichier déjà mis en place dont la ligne « fait » était
  encore en tampon dans le journal fait refuser `resume` (« existe déjà à la
  destination »). Défaut antérieur, reproduit, non corrigé.

## Plateformes

- **Linux x86_64** : construit et testé (tous les tests de ce dépôt).
- **macOS (runner GitHub `macos-latest`)** et **Windows (`windows-latest`)** :
  `cargo test --workspace` passe en natif dans la CI ; les laboratoires Docker
  (oracles) ne tournent que sous Linux. Aucun essai manuel sur une vraie
  machine.
- **Linux aarch64/musl** : compilation croisée ; test de fumée sous qemu-user.
- `scan` et `mount` ne sont pas implémentés sur Windows.
- `scan` : Linux seulement.
- Montage : Linux testé ; macOS (macFUSE/FSKit) non testé ; Windows
  (WinFsp/Dokan) non implémenté.

## Outillage

- Fuzz par mutation et proptest, pas de `cargo-fuzz` (nightly absent).
- Les tests de laboratoire (FAT/exFAT/NTFS/APFS/HFS+/Btrfs/XFS) nécessitent Docker (et un conteneur `--privileged`
  pour attacher une boucle à l'image exFAT jetable) ; le laboratoire Btrfs
  multi-périphériques exige en plus btrfs **déjà** chargé dans le noyau hôte
  (sinon *SKIPPED*, échec avec `FSBRIDGE_REQUIRE_FIXTURES=1`) car
  `mkfs.btrfs --rootdir` ne gère qu'un périphérique : les volumes sont peuplés
  par le pilote noyau sur des boucles attachées à des images jetables ; ils sont `#[ignore]`
  dans `cargo test` et lancés par `scripts/lab.sh`.
