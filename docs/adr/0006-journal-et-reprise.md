# 0006 — Journal de transfert JSONL, clés hexadécimales, reprise vérifiée par hash

**Statut** : Acceptée

## Contexte
Il faut reprendre un transfert interrompu (crash, Ctrl-C, support débranché)
sans recopier ce qui est fait et sans faire confiance à un fichier partiel.

## Décision
- État dans `$FSBRIDGE_STATE_DIR` ou `$XDG_STATE_HOME/fsbridge` ou
  `~/.local/state/fsbridge`, sous `transfers/<id>/` : `header.json` (source,
  destination, options), `journal.jsonl` (enregistrements `Done`,
  `Checkpoint`, `Failed`, `Finished`), `report.json`.
- Les clés sont l'hexadécimal des octets du chemin de destination : sans perte
  pour les noms non UTF-8 (un bug de version antérieure, corrigé et testé).
- Les fichiers sont écrits dans `.fsbridge-<hash>.part` puis renommés sans
  écrasement. Les gros fichiers reçoivent un `Checkpoint` (256 MiB par défaut,
  après `fsync`) ; à la reprise, le préfixe partiel est **re-haché** et comparé
  avant de continuer.
- `verify <id>` re-hache source et destination à partir du journal.

## Conséquences
- Une reprise ne peut pas valider un préfixe corrompu.
- Coût : un `fsync` par checkpoint. Désactivable (`--no-journal`) au prix de
  la reprise et de `verify <id>`.
