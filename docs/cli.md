# Référence CLI

`fsbridge [--json] [-q] [--log-format text|json] [--fat-utc-offset ±HH:MM]
[--btrfs-device CHEMIN]... [--btrfs-subvol ID|CHEMIN] [--xfs-rtdev CHEMIN] <commande>`

`--fat-utc-offset` : fuseau des dates FAT (et exFAT sans décalage enregistré) ;
formes acceptées `±HH:MM`, `±HHMM`, `±HH`, `0`, `Z`, `UTC`, au plus ±24:00 ;
valeur invalide → code 64. Il est inscrit dans le journal de transfert :
`resume` et `verify` le réutilisent et refusent une valeur différente.

`--btrfs-device CHEMIN` (répétable) : autre membre (image ou périphérique,
ouvert en lecture seule) d'un volume Btrfs multi-périphériques ; l'image de
l'emplacement est un membre, l'ordre est indifférent (membres reconnus par
uuid du système de fichiers et devid). Sans tous les membres, la lecture
continue en mode dégradé si chaque donnée garde une copie (avertissement
dans `info`), sinon refus (code 10, devid manquant cité).
`--btrfs-subvol ID|CHEMIN` : sous-volume ou instantané à lire au lieu du
sous-volume par défaut — un nombre est un id, autre chose un chemin depuis le
niveau supérieur tel que `fsbridge subvolumes` l'affiche (`/` = niveau
supérieur, id 5 ; un `/` initial force un chemin : `/256`). Ces deux options
sont refusées (code 10) pour un volume non Btrfs, et inscrites dans le
journal de transfert comme `--fat-utc-offset`.

```
fsbridge subvolumes a.img --btrfs-device b.img
fsbridge --btrfs-device b.img --btrfs-device c.img --btrfs-device d.img ls -l a.img:/
fsbridge --btrfs-device b.img --btrfs-subvol snaps/lundi copy a.img:/ ./restaure
```

`--xfs-rtdev` : image (ou périphérique, ouvert en lecture seule) du
périphérique temps réel externe d'un volume XFS, celle qu'on passerait à
`mount -o rtdev=`. Sans elle, les fichiers stockés sur le périphérique temps
réel sont refusés avec une erreur explicite (code 10 ; `copy` termine en
*Partial*, code 1) et tous les autres fichiers se lisent ; `info` le signale
par un avertissement. Refusée si le volume n'est pas XFS, s'il n'a pas de
section temps réel externe, ou (format à groupes temps réel) si son
super-bloc temps réel ne correspond pas au volume (UUID, somme de contrôle).
Elle n'est **pas** inscrite dans le journal de transfert : la redonner à
`resume` et `verify`.

## Emplacements

| Forme | Sens |
|---|---|
| `disque.img:/chemin` | volume unique (ou disque non partitionné) d'une image |
| `disque.img@2:/chemin` | partition 2 (numérotation de `probe`) |
| `/dev/sdb1:/chemin` | périphérique bloc, ouvert en **lecture seule** |
| `/un/chemin` | système de fichiers de l'hôte |

Un emplacement n'est une image que si le préfixe existe et est un fichier ou
un périphérique. Sans `:`, un fichier ordinaire n'est traité comme image que
s'il porte une table de partitions ou une signature de système de fichiers
(`fsbridge stat notes.txt` vise donc le fichier de l'hôte) ; `fichier:/`
force l'interprétation comme image. `..` est refusé dans les chemins de volume ; les liens
symboliques sont résolus dans le volume (borne de 40 liens, `..` borné à la racine).

## Commandes

| Commande | Rôle | État |
|---|---|---|
| `scan` | liste les disques de l'hôte (Linux, via `/sys/block`, n'ouvre rien) | ✅ Linux ; macOS/Windows : non implémenté (erreur explicite, `probe <chemin>` reste utilisable) |
| `probe <img|dev>` | table de partitions + signatures de FS ; pour ZFS et ReFS, champ JSON `details` (étiquettes et uberblock ZFS ; en-tête, superbloc et point de contrôle ReFS) | ✅ |
| `info <loc>` | informations du volume, avertissements (journal non rejoué…) | ✅ |
| `subvolumes <img>` | Btrfs : membres (présents / manquants), sous-volumes et instantanés (id, parent, génération, ro, instantané, défaut, sélectionné, chemin) | ✅ |
| `ls [-l] [-R] <loc>` | liste | ✅ |
| `stat [--follow] <loc>` | métadonnées complètes (xattrs, plages allouées) | ✅ |
| `cat <loc>` | contenu sur stdout | ✅ |
| `hash [--algo blake3|sha256] <loc>` | empreinte | ✅ |
| `copy <src> <dest>` | transfert (voir ci-dessous) | ✅ vers l'hôte ; vers une image : refusé |
| `resume <id>` | reprise | ✅ |
| `verify <id>` | re-hachage source/destination d'un transfert | ✅ |
| `transfers` | transferts enregistrés | ✅ |
| `compare <a> <b>` | compare deux emplacements | ✅ |
| `capabilities [--destination DIR]` | matrice de capacités ; sondage d'une destination | ✅ |
| `restore-metadata <dest>` | réapplique le sidecar `preserve` | ✅ (sûr par défaut, `--trust` pour le reste) |
| `mount <loc> <dir>` / `unmount <dir>` | montage FUSE **lecture seule** | ✅ Linux ; macOS compilé, non testé ; Windows `unsupported` |
| `doctor` | diagnostic de l'environnement | ✅ |
| `completions <shell>` | complétions bash/zsh/fish/elvish/powershell | ✅ |

## `copy`

```
fsbridge copy [--metadata strict|compatible|preserve] [--verify fast|verified|strict|blake3|sha256]
              [--hash blake3|sha256] [--dry-run] [-j N] [--chunk-kib K] [--bwlimit 50M]
              [--on-collision fail|skip|rename] [--preserve-owner] [--no-sparse]
              [--no-space-check] [--no-journal] [--fast-copy never|auto|reflink]
              [-v] <source> <destination>
```

- Sémantique de destination à la `cp` : un répertoire source copié dans un
  répertoire existant devient `dest/<nom>` ; une destination absente devient la
  copie ; `img:/` fusionne le contenu dans `dest`.
- Jamais d'écrasement : un fichier existant → refus (`fail`, défaut), `skip`
  ou `rename` (`nom (fsbridge-N).ext`). Les répertoires existants sont fusionnés.
- La source n'est **jamais** supprimée (aucune option de déplacement).
- Vérification : `fast` = tailles et résultats d'E/S ; `verified` (défaut) =
  hachage de la source pendant la lecture + relecture et hachage de la
  destination ; `strict` = verified + relecture et comparaison des métadonnées
  + `fsync` des fichiers et répertoires.
- `--fast-copy` (hôte → hôte seulement, défaut `never`, ADR 0011) : `auto`
  laisse le noyau copier (`copy_file_range` ; il peut partager les extents
  sur Btrfs/XFS), `reflink` clone le fichier (`FICLONE`, `fclonefileat` :
  la copie partage les blocs de la source). Repli sur la copie normale si le
  noyau refuse (note sur l'entrée). La vérification est inchangée : en
  `verified`/`strict`, la source est relue et hachée. Le rapport donne
  `totals.fast_copy` (`cloned`, `kernel_copied`, `streamed`) et une ligne
  `fast copy (...)`.
- Ctrl-C : annulation propre (fichiers `.part` retirés, journal conservé,
  code 4), reprise par `fsbridge resume <id>`.
- Arrêt brutal (SIGKILL, plantage) : `fsbridge resume <id>` reprend aussi ;
  les entrées qui étaient en train d'être mises en place sont revérifiées
  contre la source (jamais écrasées ; une entrée différente est signalée en
  échec d'intégrité, à retirer à la main). Une fin de journal déchirée est
  ignorée (avertissement). Contre une coupure de courant, seul
  `--verify strict` ordonne journal et renommage sur disque.

## `verify <id>`

Relit le journal en flux, re-hache source et destination de chaque entrée
terminée (dans l'ordre du journal) et compare au hachage journalisé. Seuls
les échecs sont affichés, puis `verified N entries: X ok, Y failed`. Les
entrées commencées mais jamais terminées (transfert interrompu) sont listées
avec le statut `NotAttempted` (`interrupted`) et donnent le code 1. JSON :
`{"id", "checked", "ok", "not_verified", "cancelled", "failures": [...]}`.
Codes : 0, 1 (échecs ou entrées non vérifiées), 3 (intégrité), 4 (Ctrl-C).

## Codes de sortie

| Code | Sens |
|---|---|
| 0 | succès (ou dry-run) |
| 1 | succès partiel / différences trouvées (`compare`) |
| 2 | refusé (collision, politique strict, destination image…) |
| 3 | échec d'intégrité (hash différent) |
| 4 | annulé |
| 10 | erreur d'exécution (introuvable, corrompu, E/S…) |
| 64 | erreur d'usage (arguments) |

## Sorties

- `--json` : un document JSON sur stdout (rapport de transfert, listes…),
  les erreurs en JSON `{"error": {"code": …, "message": …}}`.
- `--log-format json` : diagnostics structurés (une ligne JSON par événement)
  sur stderr.
- Codes d'erreur stables : `not_found`, `not_a_directory`, `is_a_directory`,
  `corrupt`, `unsupported`, `device_error`, `io_error`, `no_space`,
  `cancelled`, `read_only`, `invalid_path`, `symlink_loop`, `already_exists`.
