# 0004 — NTFS via la crate `ntfs`, avec correctifs et confinement

**Statut** : Acceptée

## Contexte
NTFS (P1) est complexe (MFT, listes d'attributs, runlists, index B+, fixups).
La crate `ntfs` 0.4 (Colin Finck, MIT/Apache-2.0, `forbid(unsafe_code)`)
couvre ces structures. Audit avant intégration :
1. elle **ignore `initialized_size`** : les octets entre la longueur valide et
   la taille du flux sont lus depuis le disque — ce sont des restes d'anciens
   fichiers (fuite de données) ;
2. elle ne décompresse pas LZNT1 et ne gère pas EFS ;
3. elle **panique** sur des entrées hostiles (trouvé par fuzz :
   `index_entry.rs:205`, `record.rs:104`, `byteorder` via un slice trop court).

## Décision
- Utiliser la crate, encapsulée dans `fsbridge-ntfs` (lui aussi
  `forbid(unsafe_code)`).
- `initialized_size` est relu dans l'en-tête brut de l'attribut (fixups MFT
  appliqués) ; au-delà, on renvoie des zéros ; si la valeur ne peut pas être
  déterminée, la lecture **échoue** (fail-closed). Test de mutation dédié.
- Flux compressés/chiffrés et points d'analyse inconnus (dedup, placeholders
  cloud) : erreur `unsupported`, jamais un contenu faux.
- Chaque appel à la crate passe par `catch_unwind` : une panique devient une
  erreur `corrupt` sur l'entrée concernée, le transfert continue.
- Liens : reparse symlink/junction/WSL et format Interix (créé par ntfs-3g)
  ; flux nommés exposés comme xattrs `user.*` (convention ntfs-3g).

## Conséquences
- Validé contre ntfs-3g comme oracle : 194 entrées, 0 écart (contenu, ns,
  liens, liens physiques, ADS, fichiers creux, noms hostiles).
- Dépendance à `binrw` 0.11 qui déclenche un avertissement
  « future-incompat » du compilateur (à suivre en amont).
- Les paniques de la crate sont à signaler en amont (non fait : la
  publication externe n'est pas autorisée sans accord).
- Le confinement suppose `panic = "unwind"` : ne jamais passer le profil en
  `abort`.
