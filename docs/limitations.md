# Limites connues

Ce document liste ce qui **ne fonctionne pas**, fonctionne partiellement ou
n'a pas été testé. Il fait partie du contrat : une limite absente d'ici et
constatée en pratique est un bug.

## Systèmes de fichiers

- **Écriture vers un FS étranger** : non implémentée (ext4, FAT, exFAT, NTFS
  sont en lecture seule). `copy` vers une image est refusé.
- **APFS, HFS+, Btrfs, XFS, ZFS, ReFS** : détection seule (ADR 0005).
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
- **NTFS** : flux compressés LZNT1, fichiers EFS, points d'analyse inconnus
  (déduplication, OneDrive…) refusés ; descripteurs de sécurité (ACL Windows)
  non traduits ; `$EA` (métadonnées WSL) non lus ; `$LogFile` jamais rejoué ;
  les fichiers creux sont lus correctement mais copiés **denses** (plages
  allouées non remontées) ; recherche par nom exacte (pas d'up-case).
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
- **macOS (x86_64/aarch64)** et **Linux aarch64/musl** : compilation croisée
  vérifiée (voir le rapport), **aucun test exécuté**.
- **Windows** : le code spécifique (`platform.rs`) est écrit ; voir le rapport
  pour l'état de la compilation croisée ; **aucun test exécuté**. `scan` et
  `mount` ne sont pas implémentés sur Windows.
- `scan` : Linux seulement.
- Montage : Linux testé ; macOS (macFUSE/FSKit) non testé ; Windows
  (WinFsp/Dokan) non implémenté.

## Outillage

- Fuzz par mutation et proptest, pas de `cargo-fuzz` (nightly absent).
- Les tests FAT/exFAT/NTFS nécessitent Docker (et un conteneur `--privileged`
  pour attacher une boucle à l'image exFAT jetable) ; ils sont `#[ignore]`
  dans `cargo test` et lancés par `scripts/lab.sh`.
