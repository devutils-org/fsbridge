# 0003 — Lecteur ext4 écrit en Rust pur dans le projet

**Statut** : Acceptée

## Contexte
P0 = ext4. Options évaluées : lier libext2fs (C, FFI, `unsafe`, licences
LGPL/GPL à surveiller), utiliser la crate `ext4-view` (Rust pur, bonne
qualité, mais API orientée chemin sans accès aux xattrs/ACL bruts, aux plages
allouées ni au contrôle des checksums au moment de l'étude), ou écrire un
lecteur.

## Décision
Lecteur propre (`fsbridge-ext4`, `#![forbid(unsafe_code)]`) couvrant :
superbloc (dont checksum), descripteurs de groupe (64 bits, meta_bg,
bigalloc), inodes (128/256 octets, timestamps étendus, btime), extents
(profondeur, chevauchements, unwritten), blockmap ext2/3 (indirections),
répertoires linéaires et htree, inline data, xattrs (inode, bloc, EA inode),
ACL POSIX (conversion du format disque v1 vers le format VFS), symlinks
rapides/lents, `data_ranges` pour les fichiers creux. Vérification crc32c de
l'inode, des blocs d'extents, des queues de répertoire et des blocs xattr.

## Conséquences
- Contrôle complet des erreurs : toute valeur du disque est bornée avant usage.
- Validé contre 11 variantes produites par `mke2fs` (494 entrées, 0 écart) et
  par mutation (fuzz dirigé, 0 panique).
- Non supporté (refus explicite, jamais de données fausses) : fichiers chiffrés
  fscrypt (contenu), compression, `journal_dev`, `dirdata`. Le casefold est
  lu, mais la recherche par nom est exacte (pas de repli insensible à la casse).
