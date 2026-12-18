# 0007 — Politiques strict / compatible / preserve et manifeste sidecar

**Statut** : Acceptée

## Contexte
Les systèmes de fichiers n'ont pas les mêmes métadonnées (mode POSIX,
propriétaire, xattrs, ACL, précision des dates, casse, caractères interdits).
Une copie ne doit jamais perdre une information en silence.

## Décision
- `negotiate()` compare les capacités source/destination (la destination est
  **sondée empiriquement** : casse, liens, xattrs, type de FS) et produit des
  `Issue` de sévérité `Info < Transformed < Loss`.
- `strict` : refuse toute entrée ayant une perte ou une transformation sur
  nom, type, mode, propriétaire, précision mtime, xattrs, liens.
- `compatible` (défaut) : applique ce qui est possible, rapporte le reste.
  setuid/setgid retirés si le propriétaire n'est pas appliqué.
- `preserve` : comme compatible + manifeste versionné
  `<dest>/.fsbridge/metadata-v1[-<id>].json` (format `fsbridge-metadata`,
  version 1) contenant tout ce qui n'a pas pu être appliqué ; `restore-metadata`
  le réapplique plus tard.
- Restauration sûre par défaut : sans `--trust`, ni setuid/setgid, ni
  propriétaire, ni xattrs hors `user.*` (un manifeste est une entrée non fiable).
- Noms : traduction réversible et déterministe (`%XX` pour les octets
  invalides, pleine chasse pour les caractères interdits, `CON.txt → CON_.txt`,
  troncature `~hash8`), détection des collisions par casse et normalisation
  Unicode **avant** d'écrire ; politique de collision `fail` par défaut.

## Conséquences
- Aucune perte silencieuse : chaque transformation est dans le rapport.
- Coût : un passage de planification complet avant l'écriture.
