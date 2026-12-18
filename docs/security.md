# Sécurité

## Modèle de menace

1. **Image ou disque hostile** : structures forgées pour provoquer panique,
   boucle infinie, allocation géante, lecture hors bornes, fuite de données ou
   évasion de chemin.
2. **Destination piégée** : liens symboliques dans l'arborescence de
   destination pour écrire hors de celle-ci ; fichiers existants à écraser.
3. **Manifeste sidecar non fiable** : tentative de réappliquer setuid,
   propriétaire ou xattrs `security.*`.
4. **Erreurs de manipulation** : écrire sur le mauvais disque, monter en
   écriture, rejouer un journal.

## Mesures

| Menace | Mesure | Vérification |
|---|---|---|
| lecture hors bornes | `BlockDevice::read_at` vérifie `offset + len ≤ size` en arithmétique contrôlée ; parseurs `forbid(unsafe_code)` | proptest sur block/partition/probe/ext4/fat |
| débordements entiers | `checked_*` sur les tailles disque ; débordement réel trouvé par fuzz dans exFAT (`VolumeLength × secteur`) et corrigé | `fuzz_props.rs` |
| boucles | profondeur d'extents bornée, chaînes FAT bornées par le nombre de clusters, EBR limité à 128, liens symboliques limités à 40, cycles de répertoires détectés, index NTFS borné | tests unitaires + fuzz |
| allocations géantes | répertoires ≤ 256 MiB, reparse ≤ 16 KiB, xattr NTFS ≤ 1 MiB, lectures en tampons de taille fixe | fuzz |
| paniques de dépendance | `ntfs` 0.4 panique sur entrées hostiles → `catch_unwind` → erreur `corrupt` | 36 000 mutants NTFS, 0 panique échappée |
| fuite de données périmées | NTFS : `initialized_size` honoré (zéros au-delà, fail-closed) ; exFAT : `ValidDataLength` honoré ; ext4 : extents `unwritten` lus comme zéros | test de mutation (la protection désactivée → test en échec) |
| contenu faux silencieux | compression/chiffrement non gérés → `unsupported` (ext4 fscrypt, NTFS LZNT1/EFS, reparse inconnus) | tests unitaires |
| évasion de chemin | `VPath` refuse `..` ; noms de volume validés (`/`, NUL, `.`, `..` refusés) ; parents de destination vérifiés non-symlink | test `refuses_symlinked_parent` |
| écrasement | `RENAME_NOREPLACE` ; collisions détectées avant écriture ; défaut `fail` | `transfer.rs` |
| sidecar hostile | restauration sûre par défaut, `--trust` explicite | test de restauration |
| montage | toujours `ro,nosuid,nodev`, `noexec` par défaut, sans `allow_other` | `tests/mount.rs` |
| support source | ouverture `O_RDONLY`, aucune API d'écriture bloc ; journaux jamais rejoués | revue de code (`rg O_RDWR` : aucun) |

## Code `unsafe` et FFI

Voir le tableau de `docs/architecture.md`. Tous les parseurs sont
`#![forbid(unsafe_code)]`. Les appels système de `fsbridge-native` sont
encapsulés dans `platform.rs`, chacun avec un commentaire `SAFETY:`.
Dépendances contenant du code `unsafe` : `fuser` (FFI FUSE, montage
uniquement), `libc`, `blake3` (SIMD), `crc32fast`, `ntfs`/`binrw` (aucun
`unsafe` dans `ntfs`).

## Fuzzing

- `proptest` : entrées aléatoires pour partitions, sondes, ext4, FAT, exFAT,
  traduction de noms (toujours un nom valide).
- `crates/fsbridge-cli/examples/mutfuzz.rs` + `scripts/fuzz.sh` : mutation
  d'images réelles, ciblée sur les blocs effectivement lus par un parcours
  propre ; ext4 ouvert sans vérification de checksum pour atteindre les
  parseurs profonds. Résultats de la campagne : ext4 (8 variantes, 3 200
  mutants), FAT12 (9 000), exFAT (150), NTFS (≈ 40 000) — 0 panique échappée.
- Pas de `cargo-fuzz`/libFuzzer : nécessite une chaîne nightly absente de
  l'environnement ; le harnais par mutation est sans dépendance et
  reproductible (graine).

## Problèmes à signaler en amont (non signalés : publication externe non autorisée)

- `ntfs` 0.4 : paniques sur indexation (`index_entry.rs:205`,
  `record.rs:104`, lecture `byteorder` hors bornes) ; `initialized_size`
  ignoré (lecture d'octets périmés).
- `binrw` 0.11 : avertissement « future incompatibility » du compilateur.
