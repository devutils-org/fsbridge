# 0001 — Backends étrangers en lecture seule ; l'écriture ne vise que l'hôte

**Statut** : Acceptée

## Contexte
Le cahier des charges demande la lecture de nombreux systèmes de fichiers et
interdit de modifier les disques de l'utilisateur, de monter en écriture une
partition inconnue, d'activer une écriture expérimentale sur un disque physique
ou de rejouer un journal sur un support ouvert en lecture seule. Écrire
correctement ext4, NTFS, APFS… (allocation, journal, checksums, arbres B)
est un projet par système de fichiers, et une erreur détruit des données.

## Décision
- Tous les backends étrangers (`fsbridge-ext4`, `fsbridge-fat`, `fsbridge-ntfs`)
  implémentent uniquement `FilesystemReader`. Leur capacité `write` vaut `no`.
- `fsbridge-block::FileDevice` ouvre les fichiers et périphériques en
  `O_RDONLY`. Aucune API d'écriture de bloc n'existe dans le projet.
- Seul `fsbridge-native` (le système de fichiers de l'hôte, via le noyau)
  implémente `FilesystemWriter`.
- `copy` refuse une image comme destination (code `unsupported`).
- Les journaux (`ext4 needs_recovery`, `$LogFile` NTFS, volume exFAT « dirty »)
  ne sont **jamais** rejoués ; la situation est signalée par un avertissement.

## Conséquences
- Sécurité : aucun chemin de code ne peut écrire sur un support source.
- Limite : pas d'écriture vers ext4/NTFS/exFAT d'une image ; pour cela,
  l'utilisateur passe par le pilote de son OS (ou `fsbridge mount` + un autre
  outil en lecture). C'est documenté comme travail futur, à condition de
  disposer d'images jetables et d'un oracle (`e2fsck`, `chkdsk`) pour valider.
- Un volume avec journal non rejoué peut paraître incohérent ou en retard :
  l'avertissement est affiché par `info`, `copy` et dans le rapport.
