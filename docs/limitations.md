# Limites connues

Ce document liste ce qui **ne fonctionne pas**, fonctionne partiellement ou
n'a pas été testé. Il fait partie du contrat : une limite absente d'ici et
constatée en pratique est un bug.

## Systèmes de fichiers

- **Écriture vers un FS étranger** : non implémentée (tous les systèmes
  étrangers sont en lecture seule). `copy` vers une image est refusé.
- **ZFS, ReFS** : détection seule (ADR 0005) ; toute lecture de fichier est
  refusée (`unsupported`, code 10).
  - **ZFS** : `probe` décode les quatre étiquettes d'un périphérique (nvlist
    XDR : nom et GUID du pool, version, txg de configuration, état, arbre de
    vdev, `features_for_read`) et l'anneau d'uberblocks, sommes SHA-256
    « label » vérifiées, et rapporte l'uberblock valide le plus récent **de ce
    périphérique** : pour un pool à plusieurs vdev, l'uberblock choisi par
    l'import est le plus récent de tous les périphériques (OpenZFS n'en écrit
    qu'un sous-ensemble à chaque txg au-delà de 3 vdev de premier niveau).
    Seul le format d'étiquette classique (256 KiB) est lu. Validé contre zdb
    sur des pools écrits par `ztest` (OpenZFS 2.4.5 en espace utilisateur) :
    **aucun pool créé par `zpool create` et le module noyau** (module absent
    et chargement interdit ici), aucun pool big-endian réel (testé seulement
    sur étiquettes fabriquées), pas de pool chiffré ni de vdev à étiquette
    étendue. `zdb -l -u` ne vérifie pas la somme des uberblocks (constaté :
    un uberblock corrompu y reste affiché) ; FSBridge suit l'import, qui la
    vérifie.
  - **ReFS** : `probe` lit l'en-tête de volume (version, taille de cluster,
    numéro de série, somme FSRS vérifiée selon l'algorithme documenté par
    Microsoft, copie dans le dernier secteur), le superbloc (bloc de
    métadonnées 30) et les points de contrôle (le plus récent par numéro de
    séquence). **Sommes de contrôle des blocs de métadonnées (CRC32C, CRC64,
    SHA-256) non vérifiées** : leur couverture n'est pas documentée et les
    variantes simples essayées ne correspondent pas aux volumes Windows.
    Disposition issue de la documentation de libfsrefs (pas de spécification
    Microsoft, aucun lecteur ReFS sous Linux). Validé sur 9 volumes écrits
    par Windows 10/11 (ReFS 3.4, 3.7, 3.9, 3.10, 3.14 ; clusters 4 et 64 KiB)
    du corpus public forefst (CC BY 4.0) : version et cluster identiques au
    manifeste du corpus ; le numéro de série et le GUID de volume ne sont
    recoupés qu'avec la copie de l'en-tête (pas de sortie Windows
    disponible). **ReFS 1.x (Windows 8 / 2012) non validé** (aucune image),
    ni les secteurs de 4 KiB. libfsrefs (seul autre lecteur) n'a pas pu servir
    d'oracle : il n'existe ni paquet ni version publiée, et sa construction
    depuis git n'a pas été autorisée dans cet environnement. Sur un volume
    mis à niveau 3.4 → 3.14 par Windows 11, la copie de l'en-tête dit encore
    3.4 : signalé, pas traité comme une erreur.
- **ext4** : contenu des fichiers fscrypt refusé (noms chiffrés non
  déchiffrés) ; compression, `journal_dev`, `dirdata` refusés ; casefold :
  recherche exacte seulement ; le journal n'est jamais rejoué (un volume
  `needs_recovery` peut être en retard sur son journal : avertissement).
- **FAT** : les dates sont en heure locale sans fuseau, lues comme UTC par
  défaut ; `--fat-utc-offset ±HH:MM` (au plus ±24:00) fixe le fuseau (il
  s'applique aussi aux dates exFAT sans décalage enregistré) et est inscrit
  dans le journal : `resume`/`verify` le réutilisent, une valeur différente est
  refusée. Recherche insensible à la casse : noms longs repliés avec la table
  up-case recommandée par la spécification exFAT (supposée proche de Windows,
  non vérifiée sur Windows ; Linux vfat en `iocharset=ascii` ne replie que
  l'ASCII, mtools suit les règles de la libc) ; alias 8.3 reconnus ; noms
  ambigus (plusieurs entrées égales à la casse près) refusés. La table ne
  replie ni ß/ẞ, ı/İ, ſ, µ, K/Å/Ω (symboles), les variantes grecques ϐ…ϵ,
  les digrammes ǅ/ǈ/ǲ, ni les ajouts Unicode postérieurs à 2008 (latin
  étendu C/D, géorgien mtavruli, cherokee minuscule…), ni hors BMP : comme
  le pilote exfat de Linux (1 422 recherches identiques) ; **Windows n'a pas
  pu être consulté** : son FAT replie avec la table de casse du système, qui
  peut différer pour ces caractères.
  Les noms courts 8.3 sans nom long sont décodés en page de code 437 ; pas de
  propriétaire ni de mode (le bit DOS lecture seule retire les droits
  d'écriture à la destination).
- **FAT et exFAT, point ou espace final** : à la création, Linux retire les
  points finaux (vfat et exfat), refuse l'espace finale sur vfat et la garde
  sur exFAT (observé dans le laboratoire) ; Win32 retire les deux (selon la
  documentation Microsoft, non vérifié ici). D'autres outils peuvent écrire
  de tels noms. Politique,
  vérifiée contre les pilotes vfat/exfat : `read_dir` montre le nom tel
  qu'enregistré ; le nom exact l'emporte toujours (`foo.` donne `foo.` même
  si `foo` existe ; Linux donne `foo` et ne peut pas ouvrir `foo.`) ; sinon,
  comme Linux, la recherche retire les points finaux (`FOO.` → `foo`), puis
  essaie le nom tel quel (`DOT.` → `dot.`, que Linux ne trouve pas). Les
  espaces finales ne sont pas retirées (comme Linux ; Win32 les retire :
  non vérifié sur Windows). `foo` et `foo.` restent deux fichiers distincts
  à la copie ; vers une destination Windows le point ou l'espace final est
  remplacé (`．`, `␠`) par la traduction des noms. Un nom fait uniquement de
  points n'a pas été testé.
- **exFAT** : recherche insensible à la casse avec la table up-case du volume
  (somme de contrôle, correspondances obligatoires et couverture vérifiées ;
  NameHash vérifié, une incohérence est signalée corrompue). Si la table est
  inutilisable : avertissement, repli ASCII seulement, les autres variantes
  sont refusées (Linux utilise sa table intégrée).
- **NTFS** : LZNT1 décompressé (unités de 16 clusters, clusters ≤ 4 KiB) ;
  WOF/CompactOS (XPRESS/LZX), fichiers EFS et points d'analyse inconnus
  (déduplication, OneDrive…) refusés ; descripteurs de sécurité (ACL Windows)
  non traduits ; `$EA` (métadonnées WSL) non lus ; `$LogFile` jamais rejoué.
  Une liste de runs qui ne couvre pas la longueur de données valide est
  signalée corrompue (et non lue comme un creux). Recherche insensible à la
  casse via la table `$UpCase` ; `ls` rend les noms exacts.
- **APFS** : volume 0 par défaut (les autres signalés) ; volumes chiffrés
  (FileVault), scellés (volume système signé), Fusion, rotation de clé
  refusés ; fichiers « dataless » (iCloud) refusés ; decmpfs décodé (voir
  HFS+ ci-dessous) ;
  instantanés ignorés ; recherche par nom exacte (pas de repli casse /
  normalisation) ; plafonds : 64 MiB de valeurs xattr par inode. **Seul
  oracle écrit par macOS : 10 entrées** ; arbres multi-niveaux, liens
  physiques, creux et noms non hachés validés seulement sur images
  synthétiques contrôlées par libfsapfs.
- **decmpfs (APFS et HFS+)** : types 1, 3/4 (zlib), 7/8 (LZVN), 9/10 (blocs
  stockés), 11/12 (LZFSE) décodés par des décodeurs maison sans `unsafe` ;
  types 5 (creux), 13/14 (LZBITMAP) et inconnus refusés ; un fichier compressé
  qui a aussi des données dans sa branche de données est refusé ; liens
  symboliques HFS+ compressés refusés. Le marqueur « bloc stocké » de LZFSE
  est incertain (0xFF pour libfsapfs/libfshfs, 0x06 pour hfsfuse) : les deux
  sont acceptés. **Validé seulement sur des images synthétiques** : aucune
  image publique écrite par macOS ne contient de fichier compressé. Un fichier
  ouvert garde au plus 64 KiB de données décodées en cache ; un fichier en
  ligne de plus de 64 KiB est redécodé à chaque lecture.
- **HFS+/HFSX** : journal jamais rejoué ; HFS standard
  refusé ; ACL exposées en xattr brutes ; liens physiques de répertoires (Time
  Machine) : chaque chemin devient un répertoire distinct (contenu dupliqué à
  la copie) ; xattr ≤ 64 MiB par valeur ; aucune image écrite par macOS au-delà
  de celles de dfvfs.
- **Btrfs** : profils SINGLE, DUP, RAID1/RAID1C3/RAID1C4, RAID0 et RAID10,
  sur un ou plusieurs périphériques (`--btrfs-device`, membres reconnus par
  fsid/devid/uuid de périphérique, dans n'importe quel ordre). **RAID5/RAID6
  refusés** : l'arborescence reste listable si les métadonnées sont en RAID1,
  mais toute lecture d'un bloc RAID5/6 échoue (`unsupported`) ; aucune
  reconstruction par parité. Membre absent : accepté (avertissement
  « degraded ») seulement si chaque chunk garde une copie complète, sinon
  refus explicite (`not_found`, devid et chunk cités). Un membre de génération
  plus ancienne (périmé) est écarté, jamais mélangé. Copie défectueuse
  (somme de contrôle, E/S, périphérique absent) : l'autre copie est lue,
  secteur par secteur pour les données ; le nombre de replis est signalé dans
  `info` ; rien n'est réparé (lecture seule, faire un `btrfs scrub`).
  extent-tree-v2, zoned, raid-stripe-tree refusés ; journal (tree log)
  jamais rejoué ; sous-volume par défaut lu, un autre sous-volume ou
  instantané au choix (`--btrfs-subvol` id ou chemin, `fsbridge subvolumes`) ;
  les sous-volumes imbriqués apparaissent comme répertoires ; dans un
  instantané, un sous-volume imbriqué de la source apparaît, comme dans le
  noyau, en répertoire vide (date : celle du répertoire parent, le noyau met
  l'heure courante) ; secteurs sans somme de contrôle refusés sauf inodes
  `NODATASUM`. Volumes multi-périphériques validés seulement sur images
  jetables peuplées par le noyau Linux (pas de disques réels, pas de volume
  ayant subi `btrfs replace`/`balance` en cours). `--btrfs-device` ne prend
  que des chemins de fichiers ou de périphériques (pas la syntaxe `img@N`).
  Les options `--btrfs-*` s'appliquent à toutes les images d'une commande :
  `compare` de deux images différentes avec `--btrfs-device` échoue (comparer
  deux sous-volumes d'une même image se fait sans option, par leurs chemins). Les images de test
  `mkfs.btrfs --rootdir` (btrfs-progs 7.3) **tronquent silencieusement
  l'arborescence au-delà de 31 niveaux** : limite de l'outil, confirmée par
  `dump-tree`, pas du lecteur.
- **XFS** : journal jamais rejoué (journal sale signalé par un
  avertissement ; journal externe non vérifié) ; fichiers au format LOCAL
  signalés corrompus. Les oracles de journal sale, d'ACL et de liens
  symboliques sur deux blocs sont des images éditées octet par octet.
- **XFS temps réel** : lu avec l'image du périphérique temps réel
  (`--xfs-rtdev`, `XfsFs::open_with_rt`) — format classique (toute taille
  d'extent temps réel, v4 et v5), groupes temps réel (`rtgroups`, xfsprogs
  ≥ 6.13, numéros de blocs segmentés) et zoned (section temps réel externe
  ou interne `rtstart`). Sans l'image, les fichiers temps réel sont refusés
  explicitement ; métadonnées, listes et xattrs restent lisibles. Limites :
  au format **classique**, le périphérique temps réel n'a pas de
  super-bloc : **une mauvaise image de la bonne taille n'est pas
  détectable** (avertissement à l'ouverture, données lues fausses) ; seul le
  format à groupes temps réel est vérifié (magic, UUID, CRC). Les groupes
  temps réel avec trous d'adresses (`zone_gaps`, vrais disques zonés dont la
  capacité de zone est inférieure à la taille de zone) sont **refusés** :
  impossibles à produire sur une image fichier, donc non validables ici. Ni
  le bitmap/résumé temps réel, ni les btrees rmap/refcount temps réel ne
  sont lus (inutiles à la lecture). Image temps réel tronquée : avertissement,
  puis erreur d'E/S sur les fichiers au-delà de la fin. La chaîne de
  validation utilise un noyau Linux invité (QEMU/KVM dans Docker) : seuls
  les modes `chattr +r`, `rtinherit` et le défaut des volumes zoned ont été
  produits ; le repli TCG (sans `/dev/kvm`) n'a pas été exécuté localement.
  L'option CLI n'est pas inscrite dans le journal de transfert.
- **Volumes chiffrés** (LUKS, BitLocker, FileVault) : détectés, non ouverts.

## Transfert

- Pas de déplacement (la source n'est jamais supprimée) : voulu.
- Hôte → hôte, copie rapide (`--fast-copy auto|reflink`, ADR 0011) :
  désactivée par défaut. `auto` (`copy_file_range`) **partage les extents**
  sur Btrfs (constaté au labo : `filefrag` les marque `shared`), comme un
  clone ; `reflink` produit toujours une destination qui partage les blocs de
  la source : pas de seconde copie physique, et la relecture `strict` lit ces
  blocs partagés. La source reste lue et hachée en `verified`/`strict`.
  Repli sur la copie normale sur EXDEV, EOPNOTSUPP, ENOSYS, ENOTTY, EINVAL,
  EPERM, EACCES (note par fichier) ; entre systèmes de fichiers différents
  (tmpfs → Btrfs) `auto` et `reflink` retombent tous deux sur la copie
  normale (noyau 7.3). Non implémentée sous **Windows** (ReFS/Dev Drive
  seulement, non fait) ; **macOS** (`fclonefileat`) validé seulement par la
  CI `macos-latest`, l'ACL héritée par le clone n'est pas retirée (mode et
  xattrs le sont) ; `auto` n'a pas d'équivalent sur macOS (copie normale).
  **XFS** : validé seulement dans la CI (module xfs non chargé sur la
  machine de développement ; le labo refuse de le charger). Pas de copie
  rapide pour un fichier repris ni pour une source image. Les mesures de
  temps du labo (images en mémoire, machine partagée) sont indicatives.
- Les fichiers creux d'une source **hôte** sont recopiés pleins (le lecteur
  natif ne publie pas ses plages de données) ; un clone `reflink` conserve
  les trous.
- Le niveau `fast` ne détecte **pas** une corruption silencieuse de la
  destination (seules les tailles et erreurs d'E/S sont contrôlées) : testé et
  documenté. Utiliser `verified` (défaut) ou `strict`.
- La relecture `verified` peut être servie par le cache de pages : elle
  vérifie le chemin écriture → lecture du noyau, pas le support physique.
  `strict` fait un `fsync` et demande l'éviction du cache avant relecture
  (`posix_fadvise`), sans garantie absolue selon le FS.
- `btime` n'est pas réglable sur Linux (rapporté en `Info`).
- Sans `renameat2` (anciens noyaux, certains FS réseau), le renommage sans
  écrasement retombe sur `link`+`unlink`, puis sur un contrôle d'existence +
  `rename` qui a une fenêtre de course (rapportée dans les notes).
- Propriétaire : appliqué seulement en root avec `--preserve-owner`.
- **Mémoire des très grands arbres** : plan et résultats sont des
  enregistrements compacts ; au-delà de 64 MiB chacun (`--spill-threshold-mib`),
  ils débordent dans `<répertoire d'état>/spill` (fichier supprimé dès sa
  création et en 0600 sous Unix, supprimé à la fermeture sous Windows ; il
  contient chemins source et métadonnées). Mesuré : 169 MiB de pic pour une
  copie d'un million d'entrées (2,3 GiB avant). Restent proportionnels au
  nombre d'entrées : les clés de collision du plus large répertoire en cours
  (≈ 160 o par entrée d'un répertoire plat), la table de nœuds du lecteur
  (≈ 60–75 o par nœud pour l'hôte), l'ensemble des entrées déjà faites lors
  d'une reprise (≈ 100 o par entrée), la liste des blocages d'un plan refusé.
- **`verify`** lit le journal en flux : mesuré 157 MiB de pic pour un million
  d'entrées (1 006 MiB avant ; 222 MiB sur un journal écrit par l'ancienne
  version, écart non expliqué, voir `benchmarks/README.md`). Restent
  proportionnels au nombre d'entrées : ≈ 8 o d'emplacement et ≈ 16–32 o de
  table de hachage par destination, la table de nœuds du lecteur, et le
  listage du plus large répertoire source. Les entrées sont vérifiées dans
  l'ordre du journal (plus triées par chemin). Comme la copie, l'index
  déborde dans `<répertoire d'état>/spill`.
- **Reprise après un arrêt brutal** (corrigé, voir `docs/validation.md`) :
  avant, les lignes « fait » restaient dans un tampon du processus ; un
  fichier déjà renommé à sa place n'avait donc aucune trace et `resume` le
  refusait (« existe déjà à la destination »). Désormais chaque
  enregistrement est écrit d'un seul `write`, et un enregistrement
  `started` précède chaque mise en place (fichier, lien, fifo). À la
  reprise, une entrée `started` sans `done` est **revérifiée** (hachage
  source et destination ; même inode pour un lien physique, même cible pour
  un lien symbolique, même type pour une fifo) puis acceptée, ou signalée
  en échec d'intégrité et **jamais écrasée** (à retirer à la main). Limites :
  - garanti contre la mort du **processus** (SIGKILL, OOM, panique) à tous
    les niveaux ; contre une **coupure de courant**, seul `strict` force le
    `started` sur disque (`fsync`) avant le renommage. En `verified`/`fast`
    après une coupure, la reprise peut refuser une entrée (collision) ou la
    signaler corrompue, jamais l'écraser. Aucune coupure de courant réelle
    n'a été testée (seulement des SIGKILL et des fins de journal déchirées ou
    remplies de zéros fabriquées) ;
  - une fin de journal déchirée (ligne incomplète ou illisible en dernier)
    est ignorée et coupée avant d'écrire à nouveau ; une ligne illisible
    **suivie** d'enregistrements valides fait refuser `resume`/`verify`
    (journal endommagé : rien n'est deviné) ;
  - deux enregistrements par fichier (journal ≈ 40 % plus gros) et un appel
    système par enregistrement ; sur un million de fichiers vides, pas
    d'écart de durée mesurable (un essai) ;
  - les `.part` d'entrées qui ont disparu de la source entre les deux
    exécutions ne sont pas supprimés ; rien n'empêche deux `resume`
    simultanés du même transfert ;
  - un manifeste `preserve` du même identifiant de transfert est remplacé
    à la reprise (son nom contient l'identifiant unique du transfert) ;
  - `verify` signale (code 1, statut `not_attempted`) les entrées
    commencées mais jamais terminées au lieu de les ignorer.
- **Lecture de la source hôte** : corrigé. La sonde de capacités du lecteur
  hôte créait puis supprimait des fichiers `.fsbridge-probe-*` dans la racine
  de la source (et `copy --dry-run` dans le parent de la destination). Le
  lecteur et le dry-run n'écrivent plus rien : la casse est déduite d'une
  entrée existante (nom à casse inversée résolu vers le même inode), sinon
  du type de système de fichiers, comme le support des liens et des xattrs
  (déduit, pas essayé). Test : `crates/fsbridge-cli/tests/source_untouched.rs`.
  `fsbridge capabilities <dest>` et `doctor` (répertoire courant) sondent
  toujours par écriture : ils visent une destination.

## Plateformes

- **Linux x86_64** : construit et testé (tous les tests de ce dépôt).
- **macOS (runner GitHub `macos-latest`)** et **Windows (`windows-latest`)** :
  `cargo test --workspace` passe en natif dans la CI ; les laboratoires Docker
  (oracles) ne tournent que sous Linux. Aucun essai manuel sur une vraie
  machine.
- **Linux aarch64/musl** : compilation croisée ; test de fumée sous qemu-user.
- `scan` et `mount` ne sont pas implémentés sur Windows.
- `scan` : Linux seulement.
- Montage : Linux testé ; macOS (macFUSE/FSKit) non testé ; Windows
  (WinFsp/Dokan) non implémenté.

## Outillage

- Fuzz par mutation et proptest, pas de `cargo-fuzz` (nightly absent).
- Les tests de laboratoire (FAT/exFAT/NTFS/APFS/HFS+/Btrfs/XFS/ZFS) nécessitent Docker (et un conteneur `--privileged`
  pour attacher une boucle à l'image exFAT jetable) ; le laboratoire Btrfs
  multi-périphériques exige en plus btrfs **déjà** chargé dans le noyau hôte
  (sinon *SKIPPED*, échec avec `FSBRIDGE_REQUIRE_FIXTURES=1`) car
  `mkfs.btrfs --rootdir` ne gère qu'un périphérique : les volumes sont peuplés
  par le pilote noyau sur des boucles attachées à des images jetables ; ils sont `#[ignore]`
  dans `cargo test` et lancés par `scripts/lab.sh`.
- Le laboratoire ReFS demande le téléchargement de 2,9 Go d'images
  (`scripts/fetch-refs-fixtures.sh`) : absent de la CI, sauté par
  `scripts/lab.sh` si les images manquent (affiché).
