# 0009 — Validation par oracles indépendants

**Statut** : Acceptée

## Contexte
Tester un lecteur avec des images qu'il a lui-même interprétées prouve peu.

## Décision
Chaque backend est comparé à une implémentation indépendante :
- ext2/3/4 : images produites par `mke2fs -d` (11 variantes) depuis un jeu de
  données semé, patchées par `debugfs` (ns, dates > 2038, propriétaires),
  contrôlées par `e2fsck -fn` ; référence = manifeste de la source.
- FAT : `mkfs.vfat` + `mtools` ; exFAT : pilote noyau Linux (boucle, dans un
  conteneur) ; NTFS : `ntfs-3g`, et **manifeste produit par ntfs-3g lui-même**
  (binaire `fsbridge-lab` statique dans le conteneur).
- Fuzz : proptest (entrées aléatoires) + fuzz par mutation dirigé par les
  blocs effectivement lus (`examples/mutfuzz.rs`).
- Tests de mutation du correctif : on désactive volontairement une protection
  pour vérifier que le test échoue (fait pour `initialized_size`).

## Conséquences
- Les écarts trouvés sont attribués au bon composant (ex. mtools tronque les
  emoji hors BMP à l'écriture : limite de l'outil, pas du lecteur).
- Les tests Docker sont `#[ignore]` et lancés par `scripts/lab.sh`.
