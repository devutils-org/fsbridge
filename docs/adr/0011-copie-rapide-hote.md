# 0011 — Copie rapide hôte → hôte (`--fast-copy`), opt-in, vérification inchangée

**Statut** : Acceptée

## Contexte
Pour une copie hôte → hôte, FSBridge lit chaque octet de la source, le hache,
l'écrit, puis relit la destination (`verified`). Les noyaux savent copier
sans passer par l'espace utilisateur : `copy_file_range(2)` (Linux),
clonage d'extents `FICLONE` (Btrfs, XFS, OCFS2, bcachefs…), `clonefile(2)` /
`fclonefileat` (macOS, APFS), `FSCTL_DUPLICATE_EXTENTS_TO_FILE` (Windows,
ReFS / Dev Drive seulement).

Ces chemins changent deux choses que l'utilisateur doit choisir :

1. **Les octets écrits ne sont plus ceux que FSBridge a hachés.** Le hachage
   de la source doit être fait à part, sinon `verified` ne vérifie plus rien.
2. **Un clone n'est pas une copie physique indépendante** : source et
   destination partagent les mêmes blocs. Une corruption de ces blocs touche
   les deux ; `strict` relit (à froid) des blocs qui sont ceux de la source.
   Constaté au labo : sur Btrfs, `copy_file_range` lui-même **clone** (le
   noyau passe par `remap_file_range` dans un même système de fichiers) ;
   `auto` n'est donc pas « une copie sans partage ».

## Décision
- Option `--fast-copy never|auto|reflink`, **défaut `never`** : par défaut,
  la copie reste une copie physique indépendante écrite par FSBridge, et le
  hachage porte sur les octets mêmes qui ont été écrits.
  - `auto` : `copy_file_range` par segments de 64 MiB (taille de bloc
    `--chunk-kib` sous `--bwlimit`), aux mêmes décalages (les trous connus
    du lecteur sont sautés), annulation, progression, points de reprise
    journalisés comme le chemin normal. Le noyau peut cloner ou copier côté
    serveur (NFS, SMB) à sa discrétion.
  - `reflink` : clone du fichier entier (`FICLONE` sous Linux,
    `fclonefileat` sous macOS). Sur macOS, le clone hérite du mode, des
    xattrs et de l'ACL de la source : mode remis à 0600 et xattrs retirés
    avant que le plan applique ses propres métadonnées (l'ACL n'est pas
    retirée, voir limites).
- **Seulement** quand le lecteur source expose des fichiers hôte
  (`FilesystemReader::host_file`, implémenté par le seul lecteur natif) : une
  image n'est jamais concernée. Un fichier en reprise (préfixe partiel)
  garde le chemin normal, qui revalide le préfixe. Les fichiers sans données
  (vides) aussi.
- **Vérification inchangée** :
  - `fast` : contrôle de taille par relecture, aucun hachage (comme avant) :
    c'est là que la copie rapide gagne le plus, la source n'est pas lue ;
  - `verified` / `strict` : la source est **lue et hachée** par le lecteur
    (en parallèle de la relecture de la destination) et comparée au hachage
    de la destination relue ; `strict` garde `fsync` + éviction du cache.
    Un fichier dont le hachage diffère n'est jamais renommé à son nom final
    (testé avec un « noyau » qui copie un leurre).
- **Repli propre** : EXDEV, EOPNOTSUPP/ENOTSUP, ENOSYS, ENOTTY, EINVAL,
  EPERM, EACCES (et `copy_file_range` qui rend 0 avant la fin) → le fichier
  temporaire est remis à zéro et copié normalement, avec une note sur
  l'entrée. Toute autre erreur (EIO, ENOSPC…) fait échouer le fichier comme
  une erreur d'écriture (ENOSPC arrête le transfert).
- Le rapport compte les fichiers par chemin (`totals.fast_copy` : `cloned`,
  `kernel_copied`, `streamed`) ; un clone porte une note « shares its extents
  with the source ».
- Tout `unsafe` reste dans `fsbridge-native/src/platform.rs` ; le cœur et le
  moteur ne voient que deux méthodes de `FileSink` (`copy_range_from`,
  `clone_file_from`, non prises en charge par défaut) et `host_file`.
- **Windows** : non implémenté. `FSCTL_DUPLICATE_EXTENTS_TO_FILE` n'existe
  que sur ReFS / Dev Drive, exige des plages alignées sur les clusters et une
  dépendance (`windows-sys`) absente du projet ; `CopyFileEx` ne s'insère pas
  dans le modèle « fichier temporaire + renommage sans écrasement ».
  `auto`/`reflink` y retombent sur la copie normale (note par fichier).

## Conséquences
- Gain mesuré modeste sur une machine chargée et des images en mémoire ; le
  gain attendu (écritures évitées par le clone) n'existe que sur Btrfs/XFS/
  APFS et sur des supports réels (non mesuré ici).
- `reflink` + `strict` : la relecture à froid lit les blocs partagés avec la
  source ; elle confirme le contenu logique, pas l'existence d'une seconde
  copie physique. Documenté ; non refusé (choix de l'utilisateur).
- `auto` peut partager des extents sans le dire (choix du noyau) : c'est la
  raison pour laquelle `auto` n'est pas le défaut.
- Les fichiers creux d'une source hôte restent pleins (le lecteur natif ne
  publie pas encore ses plages de données : limite antérieure) ; avec
  `reflink` sur Btrfs/XFS, le clone conserve les trous.
- macOS (`fclonefileat`) n'est validé que par les tests de la CI
  `macos-latest` ; XFS seulement dans la CI (module non chargé sur la machine
  de développement, le labo refuse de le charger).
