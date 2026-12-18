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
  égalent rsync. Coût mémoire : ≈ 3 KiB par entrée planifiée (plan +
  journal), d'où 65–110 MiB pour 20 000 fichiers ; les tampons de données
  restent bornés (≈ 20 MiB pour les gros fichiers).
- **Image ext4** : fsbridge extrait 2,8× plus vite que `debugfs rdump`, le
  seul extracteur sans montage disponible ici, **et** vérifie l'intégrité.
- `--no-journal` s'est montré plus lent que le mode journalisé sur les gros
  fichiers (2,24 s contre 1,81 s). Hypothèse **non vérifiée** : les
  `fsync` des points de reprise (toutes les 256 MiB) lissent l'écriture
  différée, ce qui raccourcit le `sync` final.
- Non mesuré : reprise après interruption, supports lents (USB/HDD), cache
  chaud, autres systèmes de fichiers de destination, macOS/Windows.
