# Benchmarks

`benchmarks/run.sh [reps] [large_count] [large_mib] [small_count]` génère des
données semées, une image ext4 qui les contient, puis mesure plusieurs outils.
Résultats bruts conservés dans `benchmarks/results/<horodatage>/` :
`raw.jsonl` (chaque mesure), `env.txt` (machine, versions, paramètres),
`summary.md` (médianes), et éventuellement des expériences complémentaires.

## Règles d'équité

- Temps mesuré **avec** `sync -f <destination>` : un outil qui ne fait pas de
  `fsync` n'est pas avantagé.
- Cache de pages de la source évincé avant chaque mesure (`posix_fadvise`
  DONTNEED, sans root, sans effet global).
- `cp --reflink=never` : sur btrfs/XFS, `cp` clone les extents par défaut
  (coreutils ≥ 9) — ce n'est pas une copie de données. Le clone est mesuré à
  part et étiqueté comme tel ; il ne doit pas être comparé.
- rsync (absent de l'hôte) tourne dans un conteneur Alpine sur le même
  répertoire (bind mount), chronométré **dans** le conteneur.
- Médiane de N répétitions ; min–max publiés ; RSS de crête par `getrusage`.

## Résultats du 2026-12-18 (`results/20261218T085711Z`)

Ryzen 9 3900X (24 threads), 62 GiB, NVMe WD SN850X, btrfs, Linux 7.3.7,
3 répétitions. « large » = 4 × 1 GiB aléatoires ; « small » = 20 000 × 4 KiB ;
« image » = les deux dans une image ext4 (4,08 GiB).

| scénario | outil | médiane (s) | MiB/s | CPU user+sys (s) | RSS max (MiB) |
|---|---|---|---|---|---|
| large | `cp -a --reflink=never` | 2,61 | 1 571 | 1,30 | 4 |
| large | rsync `-a --whole-file` (conteneur) | 4,93 | 831 | 5,22 | 2 |
| large | fsbridge `--verify fast` | 1,81 | 2 268 | 7,14 | 20 |
| large | fsbridge `--verify verified` (défaut) | 1,99 | 2 058 | 8,82 | 20 |
| small | `cp -a --reflink=never` | 2,47 | 32 | 1,32 | 4 |
| small | rsync | 1,74 | 45 | 2,03 | 2 |
| small | fsbridge `--verify fast` | 1,95 | 40 | 5,23 | 65 |
| small | fsbridge `--verify verified` (défaut) | 2,43 | 32 | 5,69 | 70 |
| small | fsbridge `verified -j16` | 1,74 | 45 | 9,66 | 108 |
| image ext4 → hôte | `debugfs rdump` (e2fsprogs) | 9,44 | 442 | 7,30 | 4 |
| image ext4 → hôte | fsbridge `--verify fast` | 3,37 | 1 239 | 12,23 | 108 |
| image ext4 → hôte | fsbridge `--verify verified` | 3,60 | 1 161 | 14,32 | 110 |

Tableau complet (avec `--no-journal`, `-j16`, clone reflink) : `summary.md`.

## Lecture honnête

- **Gros fichiers** : fsbridge est plus rapide en temps réel que `cp`
  uniquement parce qu'il copie 4 fichiers en parallèle (`cp` est
  séquentiel). Le prix est un CPU noyau 5× plus élevé (contention entre
  écrivains concurrents) ; avec `-j 1`, fsbridge est au niveau de `cp`
  (2,85 s contre 2,61 s, 1,9 s de CPU) — voir `cpu-analysis.txt`. Le
  hachage BLAKE3 + relecture (`verified`) coûte ≈ 10 % de temps.
- **Petits fichiers** : `verified` (défaut) égale `cp` ; `fast` et `-j16`
  égalent rsync. Les tampons de données restent bornés (≈ 20 MiB pour les
  gros fichiers). Coût par entrée : voir « Très grands arbres » ci-dessous.
- **Image ext4** : fsbridge extrait 2,8× plus vite que `debugfs rdump`, le
  seul extracteur sans montage disponible ici, **et** vérifie l'intégrité.
- `--no-journal` s'est montré plus lent que le mode journalisé sur les gros
  fichiers (2,24 s contre 1,81 s). Hypothèse **non vérifiée** : les
  `fsync` des points de reprise (toutes les 256 MiB) lissent l'écriture
  différée, ce qui raccourcit le `sync` final.
- Non mesuré : reprise après interruption, supports lents (USB/HDD), cache
  chaud, autres systèmes de fichiers de destination, macOS/Windows.

## Très grands arbres (mémoire)

Pic de mémoire résidente (`fsbridge-lab measure`, getrusage), fichiers vides,
1 000 par répertoire, copie hôte → hôte ; 200 k sur tmpfs, 1 M sur btrfs
(pas assez d'inodes en tmpfs). Une seule mesure par case sauf mention ; les
durées sont bruitées.

| Scénario | avant (301196f) | après |
|---|---|---|
| 200 k, copie | 471 MiB, 7,3 s (2 essais) | 56,6 MiB, 5,7 s |
| 200 k, simulation | 279,6 MiB, 1,66 s | 36,6 MiB, 1,59 s |
| 200 k, reprise d'un transfert fini | 590,6 MiB, 2,7 s | 73,2 MiB, 3,2 s |
| 200 k dans **un seul** répertoire, copie | 455,0 MiB, 7,4 s | 67,5 MiB, 5,8 s |
| 1 M, copie | 2 390 MiB, 78,6 s | 169,1 MiB, 69,2 s |
| 1 M, simulation | 1 470 MiB, 18,8 s | 142,4 MiB, 15,0 s |
| 1 M, reprise d'un transfert fini | 3 081 MiB, 23,1 s | 319,7 MiB, 20,3 s |

Non mesuré : l'effet de `--spill-threshold-mib` plus bas ; `benchmarks/mem.sh`
(images ext4) n'a pas encore été exécuté.

### `verify` en flux (`results/20261218T191500Z-verify-memory`)

Même méthode (`fsbridge-lab measure`), 1 M fichiers vides en 1 000
répertoires de 1 000, btrfs, binaires `--release` ; « avant » = bdffa20,
« après » = cette branche. `verify` relit le journal de la copie précédente.

| Scénario | avant (bdffa20) | après |
|---|---|---|
| 1 M, `verify` | 1 006 MiB, 730,6 s | 156,7 MiB, 23,8 s (3 essais : 156,5–156,7 MiB, 23,8–24,9 s) |
| 1 M, `verify` d'un journal écrit par l'ancienne version | — | 221,8 MiB, 23,3 s (3 essais : 221,8–223,2 MiB, 23,2–23,7 s) |
| 1 M, copie (contrôle : une écriture par enregistrement de journal, deux enregistrements par fichier) | 181,4 MiB, 64,6 s | 185,4 MiB, 62,6 s (un essai chacun) |

- Mémoire : avant, tout le journal était chargé (`Vec` d'enregistrements,
  table source, liste triée des clés, puis un résultat complet par entrée).
  Après : un index compact (≈ 8 o d'emplacement + ≈ 16–32 o de table de
  hachage par destination, mesuré < 48 o par entrée dans les tests) et un
  journal d'enregistrements qui déborde sur disque au-delà de 64 MiB ; seuls
  les échecs sont conservés (eux aussi dans un journal qui déborde). Le reste
  du pic vient surtout de la table de nœuds du lecteur hôte (≈ 60–75 o par
  nœud) et des 64 MiB gardés en mémoire avant débordement.
- L'écart 157 / 222 MiB selon l'origine du journal est reproductible (3
  essais) mais **non expliqué** ; hypothèse non vérifiée : moment du
  débordement par rapport aux agrandissements de la table de hachage et à
  la fragmentation de l'allocateur.
- Durée : l'essentiel du gain ne vient pas du flux mais de la résolution des
  chemins source : le lecteur hôte n'a pas de recherche indexée (chaque
  `resolve` relit le répertoire entier, O(n × largeur)) ; `verify` garde
  désormais le listage du dernier répertoire (mémoire : le plus large
  répertoire).
- Le journal fait 267 Mo au lieu de 192 Mo (enregistrement `started` avant
  chaque mise en place, nécessaire à la reprise après arrêt brutal).
