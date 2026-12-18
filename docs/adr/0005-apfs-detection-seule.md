# 0005 — APFS (et P2/P3) en détection seule tant qu'aucun jeu de test n'est disponible

**Statut** : Remplacée en partie par [0010](0010-backends-apfs-hfsplus-btrfs-xfs.md) (ZFS et ReFS restent en détection seule)

## Contexte
APFS est P1. Deux crates Rust pures existent (`apfs` 0.5.0 MIT, sans
`unsafe` ; `apfs-core` 0.3.0, qui se déclare « design skeleton »). Pour
valider un lecteur il faut des images APFS **peuplées** dont le contenu est
connu. Sur cet environnement (Linux) : pas de macOS, `apfsprogs` ne sait créer
qu'un conteneur vide, et peupler une image exigerait de charger un module
noyau tiers (`linux-apfs-rw`), ce qui sort du cadre autorisé (ne pas modifier
la configuration du système).

## Décision
APFS, HFS+, Btrfs, XFS, ZFS, ReFS restent en **détection seule** : sonde de
signature, UUID/label quand disponibles, capacité `file_reading = no` avec la
raison. Aucun lecteur non validé n'est exposé.

## Conséquences
- Conforme à l'exigence de ne jamais présenter un support partiel comme complet.
- Travail futur : intégrer `apfs` derrière le trait `FilesystemReader`, avec un
  laboratoire sur macOS (`hdiutil create -fs APFS`, `ditto`) produisant des
  images et des manifestes de référence, puis le même protocole oracle que NTFS.
