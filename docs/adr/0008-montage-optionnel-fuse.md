# 0008 — Montage FUSE optionnel, hors du cœur, toujours ro,nosuid,nodev

**Statut** : Acceptée

## Contexte
Le montage est demandé mais optionnel. Il dépend d'une interface noyau et de
code FFI.

## Décision
- Crate séparée `fsbridge-mount` (dépend de `fuser`, qui contient le FFI ;
  `fsbridge-mount` est `forbid(unsafe_code)`). Le moteur de copie n'en dépend pas.
- Options forcées : `ro`, `nosuid`, `nodev` ; `noexec` sauf `--allow-exec` ;
  pas d'`allow_other`.
- Linux (testé) ; macOS via macFUSE compilé mais **non testé** ; Windows
  (WinFsp/Dokan) non implémenté : la commande renvoie `unsupported`.

## Conséquences
- Une image hostile ne peut pas exposer de binaire setuid ni de nœud de
  périphérique utilisable via le montage.
- Vérifié : arborescence montée = lecture directe (395 et 243 entrées, 0 écart).
