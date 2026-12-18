# Feuille de route

Priorités proposées, de la plus utile à la plus lointaine.

## Court terme
1. **Laboratoire macOS** (`hdiutil create -fs APFS`, `ditto`) : images APFS
   et HFS+ peuplées écrites par macOS (arbres multi-niveaux, liens physiques,
   creux, compression) pour remplacer les images synthétiques ; puis decmpfs
   (zlib/lzvn/lzfse) et instantanés APFS.
2. **NTFS** : signaler en amont les paniques et `initialized_size` de la
   crate `ntfs` (avec l'accord du propriétaire du projet).
3. **Tests natifs** : la CI exécute les tests sur macOS et Windows ;
   implémenter `scan` (IOKit / SetupAPI) ; valider `platform.rs` Windows
   (horodatages, attributs, ADS) sur une vraie machine.
4. **Plan en flux** pour les très grands arbres (aujourd'hui ≈ 3 KiB par
   entrée en mémoire).

## Moyen terme
5. exFAT up-case, FAT : fuseau horaire configurable.
6. Btrfs multi-périphériques (RAID1/10), XFS temps réel ; lecture des
   instantanés/sous-volumes Btrfs au choix de l'utilisateur.
7. Montage macOS (macFUSE/FSKit) testé ; Windows (WinFsp) en lecture seule.
8. Destinations hôte→hôte : `copy_file_range`/reflink optionnels quand la
   vérification n'est pas demandée.

## Long terme
9. Écriture vers des images **jetables** (FAT/exFAT d'abord), validée par
   `fsck` à chaque test, jamais activée par défaut sur un disque physique.
10. ZFS / ReFS (P3) : détection enrichie, lecture si un oracle est disponible.
