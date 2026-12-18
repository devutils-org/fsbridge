# Traduction des métadonnées

## Politiques (`--metadata`)

| | strict | compatible (défaut) | preserve |
|---|---|---|---|
| Perte/transformation de nom, type, mode, propriétaire, précision mtime, xattrs, liens | **refus de l'entrée** | appliqué au mieux + rapport | comme compatible + sidecar |
| setuid/setgid sans application du propriétaire | refus | bits retirés (rapporté) | retirés, conservés dans le sidecar |
| atime / ctime / btime | informatif | informatif | informatif + sidecar |

Sévérités : `Info` (informatif) < `Transformed` (valeur changée de façon
déterministe) < `Loss` (information non représentable). Une perte de
propriétaire n'est comptée que si l'uid/gid diffère de l'utilisateur courant.

## Sidecar (`preserve`)

`<dest>/.fsbridge/metadata-v1[-<id>].json`, format `fsbridge-metadata`,
version 1 : chemin de destination, chemin source (hex, sans perte), type,
métadonnées complètes, xattrs (hex), cible de lien (hex), lien physique
(`hard_link_of`), entrées non créées (ex. lien symbolique sur une destination
sans liens) et la liste des `Issue`.

`fsbridge restore-metadata <dest> [--sidecar F] [--names] [--trust] [--dry-run]` :

- par défaut : modes **sans** setuid/setgid, dates, xattrs `user.*`
  uniquement, pas de propriétaire ;
- `--names` : recrée les liens symboliques non créés et restaure les noms
  d'origine si la destination le permet désormais ;
- `--trust` : applique aussi setuid/setgid, propriétaire, xattrs `trusted.*`
  et `security.*` (nécessite root). À n'utiliser que pour un sidecar dont on
  connaît l'origine.

## Noms

| Problème (destination) | Traduction |
|---|---|
| octets non UTF-8 (destination UTF-8/UTF-16) | `%XX` |
| `< > : " \ | ? *` (Windows/exFAT/NTFS) | équivalent pleine chasse (`：`, `？`…) |
| caractères de contrôle | U+2400 + c (`␀`…) |
| noms réservés `CON PRN AUX NUL COM1-9 LPT1-9` (avec extension) | `CON_.txt` |
| `.` ou espace final | U+FF0E / U+2420 |
| nom > limite | tronqué + `~hash8`, extension conservée |

Collisions : clé = NFD (si la destination normalise) puis repli de casse
simple (si insensible). Détectées **pendant la planification**, avant toute
écriture. `--on-collision fail` (défaut) refuse ; `rename` ajoute
`(fsbridge-N)` ; `skip` ignore. Rien n'est jamais écrasé.

## Dates

Précision tronquée à la granularité de la destination (sondée) et rapportée.
FAT : heure locale sans fuseau, lue telle quelle comme UTC (limite
documentée) ; exFAT : décalage UTC appliqué quand il est enregistré ; NTFS :
100 ns depuis 1601 ; ext4 : ns, dates avant 1970 et après 2038 (champ
`extra`). `btime` n'est pas réglable sur Linux (rapporté en `Info`).

## Liens

- Liens physiques : reconstitués à la destination si elle les supporte
  (détection par `file_id`), sinon copies indépendantes + `Issue`.
- Liens symboliques : recréés tels quels (cible non réécrite) ; une cible
  absolue pointe vers l'hôte, pas vers le volume source (comportement POSIX).
- Fichiers spéciaux : les FIFO sont recréées ; les nœuds de périphérique et
  les sockets ne sont **jamais** créés (entrée `skipped` avec la raison dans
  le rapport ; le sidecar `preserve` conserve leurs métadonnées).
