# Feuille de route

Priorités proposées, de la plus utile à la plus lointaine.

## Court terme
1. **Laboratoire macOS** (`hdiutil create -fs APFS`, `ditto`) : images APFS
   et HFS+ peuplées écrites par macOS (arbres multi-niveaux, liens physiques,
   creux, compression) pour remplacer les images synthétiques, et valider
   decmpfs (fait, mais seulement sur images synthétiques) sur de vrais
   fichiers compressés par macOS ; puis instantanés APFS.
2. **Amont** : suivre les signalements (crate `ntfs` : PR #42 et
   `initialized_size` ; btrfs-progs #1251 ; xfsprogs `rdump`) et retirer nos
   contournements quand les versions corrigées sortent.
3. **Tests natifs** : la CI exécute les tests sur macOS et Windows ;
   implémenter `scan` (IOKit / SetupAPI) ; valider `platform.rs` Windows
   (horodatages, attributs, ADS) sur une vraie machine.
4. **Grands arbres** : plan en flux fait (169 MiB pour 1 M entrées), `verify`
   en flux fait (157 MiB et 24 s pour 1 M entrées, contre 1 006 MiB et
   730 s), reprise après arrêt brutal corrigée (SIGKILL testé) ; reste une
   recherche indexée dans le lecteur hôte (chaque `resolve` relit tout le
   répertoire) et un essai de coupure de courant réelle (machine virtuelle) pour `strict`.

## Moyen terme
5. FAT/exFAT : vérifier le repli de casse et le traitement du point et de
   l'espace finals face à Windows (fait face aux pilotes Linux : 1 422
   variantes de casse, 26 recherches de noms à point/espace final).
6. Btrfs RAID5/6 (reconstruction par parité) et validation sur des disques
   réels. (Faits : Btrfs multi-périphériques RAID1/1C3/1C4/RAID0/RAID10,
   lecture dégradée, choix du sous-volume/instantané ; XFS temps réel —
   classique, groupes temps réel, zoned ; reste `zone_gaps`, non
   productible sur image fichier.)
7. Montage macOS (macFUSE/FSKit) testé ; Windows (WinFsp) en lecture seule.
8. ~~Destinations hôte→hôte : `copy_file_range`/reflink optionnels~~ fait
   (`--fast-copy`, ADR 0011 ; la vérification reste entière). Reste :
   Windows (`FSCTL_DUPLICATE_EXTENTS_TO_FILE`, ReFS/Dev Drive), plages de
   données du lecteur natif (`SEEK_DATA`) pour garder les trous, mesures sur
   supports réels.

## Long terme
9. Écriture vers des images **jetables** (FAT/exFAT d'abord), validée par
   `fsck` à chaque test, jamais activée par défaut sur un disque physique.
10. ZFS / ReFS (P3) : détection enrichie **faite** (étiquettes et uberblock
    ZFS contre zdb ; en-tête, superbloc et point de contrôle ReFS contre des
    volumes Windows). Restent : vérifier les sommes des métadonnées ReFS ;
    ReFS 1.x ; un pool ZFS créé par le module noyau (`zpool create`) et un
    pool big-endian réel ; lecture seulement si un oracle est disponible.
