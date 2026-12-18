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
- **FAT** : les dates sont en heure locale sans fuseau, lues comme UTC ;
  les noms courts 8.3 sans nom long sont décodés en page de code 437 ; pas de
  propriétaire ni de mode (le bit DOS lecture seule retire les droits
  d'écriture à la destination).
- **exFAT** : la table de majuscules (up-case) n'est pas utilisée pour les
  recherches : la recherche est sensible à la casse.
- **NTFS** : LZNT1 décompressé (unités de 16 clusters, clusters ≤ 4 KiB) ;
  WOF/CompactOS (XPRESS/LZX), fichiers EFS et points d'analyse inconnus
  (déduplication, OneDrive…) refusés ; descripteurs de sécurité (ACL Windows)
  non traduits ; `$EA` (métadonnées WSL) non lus ; `$LogFile` jamais rejoué.
  Une liste de runs qui ne couvre pas la longueur de données valide est
  signalée corrompue (et non lue comme un creux). Recherche insensible à la
  casse via la table `$UpCase` ; `ls` rend les noms exacts.
- **APFS** : volume 0 par défaut (les autres signalés) ; volumes chiffrés
  (FileVault), scellés (volume système signé), Fusion, rotation de clé
  refusés ; fichiers decmpfs (compressés) et « dataless » (iCloud) refusés ;
  instantanés ignorés ; recherche par nom exacte (pas de repli casse /
  normalisation) ; plafonds : 64 MiB de valeurs xattr par inode. **Seul
  oracle écrit par macOS : 10 entrées** ; arbres multi-niveaux, liens
  physiques, creux et noms non hachés validés seulement sur images
  synthétiques contrôlées par libfsapfs.
- **HFS+/HFSX** : decmpfs refusé ; journal jamais rejoué ; HFS standard
  refusé ; ACL exposées en xattr brutes ; liens physiques de répertoires (Time
  Machine) : chaque chemin devient un répertoire distinct (contenu dupliqué à
  la copie) ; xattr ≤ 64 MiB par valeur ; aucune image écrite par macOS au-delà
  de celles de dfvfs.
- **Btrfs** : un seul périphérique, profils SINGLE/DUP ; RAID0/1/10/5/6,
  multi-périphériques, extent-tree-v2, zoned, raid-stripe-tree refusés ;
  journal (tree log) jamais rejoué ; sous-volume par défaut lu (les autres
  sous-volumes apparaissent comme répertoires) ; secteurs sans somme de
  contrôle refusés sauf inodes `NODATASUM`. Les images de test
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
  pour attacher une boucle à l'image exFAT jetable) ; ils sont `#[ignore]`
  dans `cargo test` et lancés par `scripts/lab.sh`.
