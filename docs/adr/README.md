# Architecture Decision Records

Format : contexte → décision → conséquences (dont les négatives). Une ADR n'est
jamais réécrite : une décision remplacée reçoit le statut « Remplacée par NNNN ».

| # | Titre | Statut |
|---|---|---|
| [0001](0001-lecture-seule-par-defaut.md) | Backends étrangers en lecture seule ; l'écriture ne vise que l'hôte | Acceptée |
| [0002](0002-api-synchrone-threads.md) | API synchrone + threads bornés plutôt qu'async | Acceptée |
| [0003](0003-lecteur-ext4-maison.md) | Lecteur ext4 écrit en Rust pur dans le projet | Acceptée |
| [0004](0004-ntfs-via-crate-ntfs.md) | NTFS via la crate `ntfs`, avec correctifs et confinement | Acceptée |
| [0005](0005-apfs-detection-seule.md) | APFS (et P2/P3) en détection seule tant qu'aucun jeu de test n'est disponible | Remplacée en partie par 0010 |
| [0006](0006-journal-et-reprise.md) | Journal de transfert JSONL, clés hexadécimales, reprise vérifiée par hash | Acceptée |
| [0007](0007-politiques-de-metadonnees.md) | Politiques strict / compatible / preserve et manifeste sidecar | Acceptée |
| [0008](0008-montage-optionnel-fuse.md) | Montage FUSE optionnel, hors du cœur, toujours ro,nosuid,nodev | Acceptée |
| [0009](0009-validation-par-oracles.md) | Validation par oracles indépendants (e2fsprogs, kernel, ntfs-3g, mtools) | Acceptée |
| [0010](0010-backends-apfs-hfsplus-btrfs-xfs.md) | Lecteurs APFS, HFS+, Btrfs et XFS écrits dans le projet | Acceptée |
| [0011](0011-copie-rapide-hote.md) | Copie rapide hôte → hôte (`--fast-copy`), opt-in, vérification inchangée | Acceptée |
