# 0002 — API synchrone + threads bornés plutôt qu'async

**Statut** : Acceptée

## Contexte
Le moteur de transfert doit être concurrent, borné en mémoire, avec
backpressure, annulation et limitation de débit. Les lectures de backends
sont des `pread` sur fichiers/périphériques : il n'existe pas d'E/S disque
asynchrone portable dans l'écosystème Rust (io_uring est Linux-only et
ajouterait de l'`unsafe`/des dépendances).

## Décision
- Traits synchrones (`read_at(&self, …)`), `Send + Sync`, sans état mutable
  partagé hormis des caches internes protégés.
- Exécution : `std::thread::scope` avec N workers (défaut 4). Pour les gros
  fichiers, un thread lecteur alimente un `sync_channel(2)` ; les tampons sont
  recyclés. Mémoire bornée par ≈ `workers × chunk × 3` (1 MiB par défaut).
- Annulation par `AtomicBool`, vérifiée entre chaque chunk ; débit limité par
  un token bucket partagé.

## Conséquences
- Pas de runtime async, pas de `Pin`, code simple à auditer.
- La backpressure est naturelle (canal borné).
- Mesuré : RSS de crête 15–50 MiB selon `-j` (voir `benchmarks/`).
- Limite : pas d'E/S « zero-copy » (`copy_file_range`, reflink) pour hôte→hôte ;
  c'est un choix assumé puisque les données transitent par le hachage.
