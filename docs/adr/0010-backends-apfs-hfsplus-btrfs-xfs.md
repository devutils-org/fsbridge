# 0010 — Lecteurs APFS, HFS+, Btrfs et XFS écrits dans le projet

**Statut** : Acceptée (remplace en partie 0005 : seuls ZFS et ReFS restent en détection seule)

## Contexte
ADR 0005 laissait APFS, HFS+, Btrfs et XFS en détection seule faute d'oracle.
Des oracles indépendants ont depuis été trouvés sans macOS ni module noyau :

- **APFS** : images écrites par macOS publiées par le projet dfvfs
  (`apfs.raw`, `apfs_encrypted.dmg`, Apache-2.0, sha256 épinglés) et
  libfsapfs (implémentation C indépendante) dans un conteneur jetable ;
- **HFS+** : `xorriso` (libisofs) produit un hybride ISO9660/HFS+ ;
  `mkfs.hfsplus` ; images dfvfs ; oracles hfsfuse et The Sleuth Kit ;
- **Btrfs** : `mkfs.btrfs --rootdir` (sans montage) ; oracle `btrfs restore`
  (lecteur en espace utilisateur de btrfs-progs) et `btrfs check --readonly` ;
- **XFS** : `mkfs.xfs -p` (sans montage) ; oracles `xfs_db rdump`,
  `xfs_repair -n`, `getfattr`.

La crate `apfs` 0.5.0 a été évaluée et écartée : très jeune, lecteur
`&mut` (verrou nécessaire pour `Send + Sync`), métadonnées incomplètes (pas
de valeurs xattr, ni atime/ctime/rdev). Aucune crate Btrfs/XFS/HFS+ en Rust
pur, sans `unsafe` et maintenue n'a été retenue.

## Décision
Quatre crates `#![forbid(unsafe_code)]`, en lecture seule :
`fsbridge-apfs`, `fsbridge-hfsplus`, `fsbridge-btrfs`, `fsbridge-xfs`. Seul
Btrfs ajoute des dépendances (toutes MIT, Rust pur) : `miniz_oxide` (zlib),
`ruzstd` (zstd, **≥ 0.9.1** : la 0.8 était vulnérable à une bombe de
décompression, RUSTSEC-2026-0344, détectée par `cargo deny` à l'intégration)
et `twox-hash` (sommes xxhash64) ; LZO est décodé dans la crate. Règles communes : sommes de contrôle vérifiées (Fletcher-64
APFS, crc32c/xxhash/sha256/blake2 Btrfs, CRC des métadonnées XFS v5),
journaux jamais rejoués, tout ce qui n'est pas implémenté (chiffrement,
decmpfs, RAID Btrfs, périphérique temps réel XFS…) refusé par
`Unsupported`, plafonds sur allocations, boucles et profondeur, fuzz par
mutation de vraies images. Chaque branche a été écrite dans un worktree
isolé, revue de façon adversariale, puis corrigée.

## Conséquences
- Lecture réelle pour les 4 systèmes, validée contre des oracles
  indépendants (chiffres dans `docs/validation.md`).
- Le seul oracle APFS **écrit par macOS** est petit (10 entrées, arbres
  d'un seul nœud) : arbres multi-niveaux, liens physiques et noms non hachés
  ne sont validés que sur des images synthétiques, contrôlées par libfsapfs.
  Un laboratoire macOS (`hdiutil`, `ditto`) reste nécessaire.
- Fichiers compressés APFS/HFS+ (decmpfs) refusés : aucun jeu de test pour
  valider une décompression.
- Plus de code à maintenir (≈ 15 000 lignes) ; compensé par l'absence de
  dépendance et par les tests d'oracle rejouables (`scripts/make-*-fixtures.sh`).
