# Feuille de route

Priorités proposées, de la plus utile à la plus lointaine.

## Court terme
1. **APFS en lecture** : intégrer la crate `apfs` derrière `FilesystemReader`
   ; laboratoire macOS (`hdiutil`, `ditto`) produisant images + manifestes ;
   protocole d'oracle identique à NTFS. Gérer d'abord les volumes non chiffrés,
   puis decmpfs (compression), puis les instantanés.
2. **NTFS** : remonter les plages allouées (copie creuse), décompression
   LZNT1, table up-case pour la recherche insensible à la casse ; signaler en
   amont les paniques et `initialized_size` de la crate `ntfs`.
3. **Tests natifs macOS/Windows** : exécuter la CI (`test-other-os`) ;
   implémenter `scan` (IOKit / SetupAPI) ; valider `platform.rs` Windows
   (horodatages, attributs, ADS) sur un vrai Windows.
4. **Plan en flux** pour les très grands arbres (aujourd'hui ≈ 3 KiB par
   entrée en mémoire).

## Moyen terme
5. HFS+ (lecture), exFAT up-case, FAT : fuseau horaire configurable.
6. Btrfs et XFS en lecture (P2), avec oracles `btrfs-progs` / `xfsprogs`.
7. Montage macOS (macFUSE/FSKit) testé ; Windows (WinFsp) en lecture seule.
8. Destinations hôte→hôte : `copy_file_range`/reflink optionnels quand la
   vérification n'est pas demandée.

## Long terme
9. Écriture vers des images **jetables** (FAT/exFAT d'abord), validée par
   `fsck` à chaque test, jamais activée par défaut sur un disque physique.
10. ZFS / ReFS (P3) : détection enrichie, lecture si un oracle est disponible.
