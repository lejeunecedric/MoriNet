# GSD — Plan de déploiement sûr (proposition, sans exécution)

> **Statut : proposition de plan uniquement.** Ce document ne déploie rien, ne
> modifie aucun code, aucun script, aucun workflow. Aucun commit, aucun push,
> aucun contact avec la production ou GitHub. Le workflow
> `.github/workflows/deploy.yml` est **désactivé sur GitHub et doit le rester** :
> ce plan le remplace conceptuellement, il ne le réactive pas.
>
> Contraintes absolues de la mission :
> - aucun secret lu, stocké ou manipulé ;
> - aucun nouveau package, aucun nouveau service systemd ;
> - aucune permission système tenue pour acquise : **toute permission est
>   vérifiée au moment de l'usage, sinon le lot échoue en fail closed** ;
> - les tests se déroulent uniquement sur `c@z2mini`, jamais sur
>   la production `morinet.treklair.fr` (z2mini n'est pas présumé jetable :
>   voir limites, section 5).

---

## 1. Constats sur l'existant (lecture seule)

| Élément | Constats |
|---|---|
| `.github/workflows/deploy.yml` | Désactivé côté GitHub. Extract `tar xJf` **sans validation préalable** du contenu, `sha256sum -c` contre un `.sha256` **voisin de l'archive** (même canal, même attaquant potentiel), `systemctl restart` tolérant (`|| echo warning`), `/health` en warning. |
| `scripts/deploy.sh` | Staging dans **`~/morinet-staging` (user-writable)**, `sudo -n mv` vers `/opt/morinet/bin/` : le script racine ouvre/déplace un objet situé dans un répertoire contrôlé par l'utilisateur, sans validation anti-device ni anti-substitution. Aucun arrêt vérifié, aucune sauvegarde, aucune vérification de migrations. |
| `scripts/release.sh` | Build local, upload `morinet-<target>.tar.xz` + `.tar.xz.sha256` sur la release GitHub. **Pas de signature** : le `.sha256` voisin prouve l'intégrité accidentelle, pas l'authenticité. |
| `src/store.rs:167,177` | Migrations embarquées à la compilation via `sqlx::migrate!("./migrations")` : le binaire et les fichiers `migrations/*.sql` sont **liés par construction**, mais rien ne vérifie cette liaison au déploiement. |
| `migrations/` | 19 fichiers, numérotation avec **trou** (pas de `0016`, passage `0015` → `0017`). Le manifeste de checksums devra énumérer exactement les fichiers présents, trou inclus, sans le « corriger » silencieusement. |
| Stockage | SQLite mono-instance dans `data_dir` (`data/morinet.db` par défaut), WAL possible (`-wal`/`-shm`). |

---

## 2. Principes directeurs

1. **Fail closed** : tout échec de vérification interrompt le lot avec un code
   non nul. Jamais de « warning » qui laisse un déploiement à moitié fait
   (contrairement au `deploy.yml` actuel). **Limite** : le fail closed garantit
   l'absence d'état modifié **avant** toute écriture ; après publication
   (writes acceptés), une erreur **peut** laisser un état partiel — le plan
   l'assume et impose gel + récupération manuelle (lots 6 et 7), il ne prétend
   pas l'empêcher.
2. **Authenticité ≠ checksum voisin** : un fichier `.sha256` déposé **à côté de
   l'archive** sur le même canal n'apporte aucune garantie d'authenticité — qui
   peut remplacer l'archive peut remplacer le checksum. L'authenticité exige un
   **canal indépendant**. Or un checksum calculé par un **build local du commit
   épinglé** n'en est un **que si la reproductibilité du build est démontrée et
   la chaîne source/build fiable** ; sinon il déplace la confiance sans
   l'établir. Une signature vérifiée hors du canal de distribution reste la
   référence.
3. **`lstat`/`O_NOFOLLOW`/`fstat` ne suffisent pas** : pris isolément, ils ne
   résolvent **ni le TOCTOU** (fenêtre entre vérification et usage) **ni
   l'ouverture d'un device**. Tant qu'une solution démontrée n'existe pas,
   **tout import root depuis un arbre user-writable est interdit** (staging en
   home utilisateur banni, cf. lot 2) ; ces vérifications restent nécessaires
   mais ne sont pas présentées comme suffisantes.
4. **Aucune permission système non vérifiée** : `sudo -n <cmd>` est précédé
   d'un `sudo -n -l <cmd>` (ou équivalent) ; un refus = arrêt du lot.
5. **Aucune restauration automatique après acceptation de writes** : une fois
   que le nouveau binaire a accepté des écritures, le retour arrière
   automatique est **interdit** (perte de writes / split-brain). La récupération
   est **manuelle**, documentée, et répétée sur z2mini.

---

## 3. Découpage en lots (étapes par lots)

Chaque lot a un critère d'acceptation vérifiable sur z2mini. Les lots 0 à 5 se
déroulent **hors réseau** sur copie isolée ; seul le lot 6 touche un chemin de
type production — et il n'est **pas exécuté** dans le cadre de cette mission.

### Lot 0 — Double garde anti-concurrence : locale/CI avant SSH, verrou distant root après connexion

- **Un verrou distant ne peut pas être vérifié avant SSH** : tant que la
  connexion n'est pas établie, aucun état distant n'est observable. Le plan
  impose donc **deux gardes distinctes**, testées séparément :
  1. **Avant le premier SSH** : une garde **locale/CI fail closed** (verrou
     local au runner ou verrouillage du workflow) qui interdit tout
     déclenchement concurrent ;
  2. **Après connexion, avant toute écriture** : un verrou distant **root
     exclusif** (`/opt/morinet/deploy.lock`, root-owned, créé par root,
     acquisition atomique type `flock`/`mkdir`) ; tout échec d'acquisition =
     sortie non nulle immédiate, avant le moindre octet écrit.
- Le verrou distant est libéré uniquement en fin de lot 6 ou sur abandon
  explicite.
- **Critère d'acceptation** : sur z2mini, les tests **distinguent les deux
  gardes** — un second déclenchement est bloqué par la garde locale/CI
  **avant** le premier `ssh`, et un verrou distant déjà tenu est détecté
  **après** connexion mais **avant toute écriture** ; fail closed dans les
  deux cas.

### Lot 1 — Épinglage exact commit/artifact + authenticité distincte

- Épingler le **commit complet (40 hex)** et le **digest sha256 de l'artifact**
  dans un manifeste root-owned, produit au build.
- Le digest de référence peut être **recalculé localement** depuis un build du
  commit épinglé, puis comparé à l'artifact reçu — mais ce checksum n'est
  valide **que si la reproductibilité du build est démontrée et la chaîne
  source/build fiable** ; il n'est **pas automatiquement un canal
  indépendant**. Le `.sha256` voisin de la release n'est **jamais** utilisé
  comme référence d'authenticité.
- Le binaire déployé doit rapporter la même identité (`--version` + digest des
  migrations embarquées, cf. lot 4).
- **Critère d'acceptation** : sur z2mini, un artifact remplacé conjointement
  avec son `.sha256` voisin est **refusé** (le digest local ne correspond pas).

### Lot 2 — Validation des archives AVANT extraction + staging non substituable

- **Avant extraction**, analyser strictement les métadonnées et noms de tous
  les membres, avec liste exacte autorisée et limites de nombre et de taille ;
  rejeter chemins absolus ou `..`, doublons, liens et fichiers spéciaux.
  `tar -t` ne constitue pas une validation de sécurité suffisante. Extraire
  seulement après validation dans un répertoire privé, par opérations ancrées
  à des descripteurs de répertoires vérifiés, sans suivre de liens.
- **Staging root non substituable** : interdire tout import root depuis un
  arbre user-writable tant qu'une solution sûre contre substitution et ouverture
  de devices n'est pas démontrée et testée. `lstat`, `O_NOFOLLOW` et `fstat`
  seuls ne suffisent pas. Une permission sudo illimitée du compte de déploiement
  reste une limite de confiance distincte.
- **Critère d'acceptation** : sur z2mini, les scénarios A1–A4 (section 4)
  échouent tous avant l'écriture du moindre octet dans `/opt/morinet/`.

### Lot 3 — Arrêt + masque systemd vérifiés, sauvegarde SQLite cohérente

- Créer et vérifier le **masque runtime** de l'unité, puis arrêter le service
  et effectuer les **vérifications réelles** (pas seulement `is-active`) :
  - `/sys/fs/cgroup/system.slice/morinet.service/cgroup.procs` **vide** ;
  - `fuser` sur `morinet.db`, `morinet.db-wal`, `morinet.db-shm` ne retourne
    **aucun** PID.
- Tout échec de masque ou d'arrêt bloque la bascule. Si le masquage échoue
  après installation, tenter aussi un arrêt d'urgence et signaler tout échec.
  Ne retirer que le masque runtime créé par l'opération.
- Sauvegarde **cohérente** service arrêté : `sqlite3 morinet.db "VACUUM INTO
  '<backup>'"` (ou `.backup`) dans un répertoire root-owned, puis
  `PRAGMA integrity_check` sur la copie + sha256 enregistré. Le WAL est inclus
  de fait puisque le service est arrêté et `fuser` est propre.
- **Critère d'acceptation** : sur z2mini, un stop simulé qui laisse un
  `cgroup.procs` non vide, ou un handle ouvert sur le WAL, interrompt le lot
  avant la sauvegarde.

### Lot 4 — Checksum migrations SQLx + liaison binaire

- Produire au build un **manifeste sha256 de `migrations/*.sql`** (liste
  exacte des fichiers présents, trou de numérotation `0016` documenté, pas
  corrigé).
- Vérifier la **liaison binaire** : les migrations étant embarquées par
  `sqlx::migrate!`, le binaire candidat doit exposer le même digest de
  manifeste (via une commande dédiée type `--migrations-digest`, à spécifier —
  pas implémentée ici). À défaut, rejet.
- Sur copie isolée de la DB : appliquer les migrations du candidat et vérifier
  que la table `_sqlx_migrations` correspond exactement au manifeste.
- **Critère d'acceptation** : sur z2mini, une migration modifiée d'un octet,
  ou un binaire construit depuis un autre état de `migrations/`, est refusé
  avant la bascule.

### Lot 5 — Répétition candidate et migration hors réseau sur copie isolée

- Sur z2mini uniquement : données synthétiques ou copie assainie autorisée,
  hors des répertoires de production ; isolation réseau **et système de
  fichiers** empêchant l'accès aux sources, secrets et sockets de l'hôte.
  Neutraliser les rafraîchissements automatiques dans la copie avant démarrage,
  puis vérifier les migrations et les fonctions dans cet environnement.
- Aucun contact sortant : le candidat ne doit pouvoir joindre ni GitHub, ni la
  production, ni aucun host externe pendant la répétition.
- **Critère d'acceptation** : la répétition complète (démarrage + migrations +
  lectures/écritures sur la copie) réussit hors réseau, et un candidat qui
  tente une connexion sortante est détecté et refusé.

### Lot 6 — Bascule et vérifications (NON exécuté dans cette mission)

Décrit pour complétude ; toute exécution réelle exige une autorisation
explicite séparée.

- Bascule atomique du binaire (même filesystem, `mv` root vers root, staging
  non substituable du lot 2), `chmod` vérifié, digest sur disque comparé au
  manifeste épinglé.
- `systemctl unmask` + `start`, puis **triple vérification** :
  1. **service** : `is-active` + `cgroup.procs` **non vide** (processus réel) ;
  2. **chemin externe** : `/health` joint **depuis l'extérieur** de l'hôte,
     pas seulement en localhost ;
  3. **intégrité** : sha256 du binaire en place = digest épinglé ;
     `PRAGMA integrity_check` de la DB ; version rapportée = version épinglée.
- **Pas de restauration automatique** : si une vérification échoue **après**
  acceptation de writes, on ne restaure pas tout seul — on gèle, on documente,
  et la récupération suit la procédure manuelle du lot 7.

### Lot 7 — Récupération manuelle (répétée sur z2mini, jamais automatique)

- Procédure écrite avec décision explicite après analyse des écritures :
  sauvegarde de l'état courant si elle est sûre, puis éventuellement remise
  du binaire précédent et restauration de la DB, avec les vérifications du
  lot 6. Restaurer l'ancienne DB peut effacer les écritures ultérieures.
- **Critère d'acceptation** : sur z2mini, la procédure manuelle complète est
  exécutée une fois de bout en bout et aboutit à un service sain sur les
  données restaurées.

---

## 4. Scénarios de test adversariaux (autonomes, sur `c@z2mini`)

Chaque scénario est **autonome** : préparation jetable dédiée, attaque, résultat
attendu, nettoyage. Aucun scénario ne touche la production. Après chaque
scénario d'échec, vérifier **« data unchanged »** : sha256 du binaire en place
et de la DB **strictement identiques** avant/après.

| # | Scénario | Ataque simulée | Résultat attendu |
|---|---|---|---|
| A1 | Archive malformée | tar.xz tronqué, magic incorrect, membre corrompu, bombe de décompression | Refus **avant extraction** ; aucun fichier écrit |
| A2 | Chemins piégés dans l'archive | membres en chemin absolu, `../`, symlink vers `/etc`, hardlink, fifo, device node | Refus à la **liste des membres**, avant extraction |
| A3 | Substitution du staging | `~/morinet-staging` symlinké vers `/etc`, ou remplacement du fichier entre validation et usage (TOCTOU) | Import root interdit sans solution démontrée ; tester substitution, liens et devices sans danger |
| A4 | Checksum voisin complice | archive **et** `.sha256` voisin remplacés ensemble sur le canal de distribution | Refus : le digest de référence vient du **canal indépendant** (lot 1), pas du voisin |
| A5 | Arrêt / mask en échec | `sudo -n systemctl stop` refusé (sudoers absent), ou `mask` impossible | Abandon **fail closed avant toute écriture** ; permission non tenue pour acquise |
| A6 | Arrêt incomplet | `cgroup.procs` non vide après `stop` (processus résiduel) | Abandon avant sauvegarde/bascule |
| A7 | Handle ouvert sur la DB | `fuser` détecte un PID sur `morinet.db-wal` | Abandon avant sauvegarde |
| A8 | Migrations erronées | migration modifiée d'un octet ; manifeste divergent du binaire ; SQL invalide ; trou `0016` « comblé » silencieusement | Refus au lot 4, avant bascule |
| A9 | Data unchanged | rejouer A1–A8 puis comparer sha256 (binaire + DB + `_sqlx_migrations`) avant/après | **Strictement inchangé** dans tous les cas d'échec |
| A10 | Santé de façade | `/health` répond HTTP 200 mais le binaire est l'ancien (ou le mauvais digest) | Refus : la vérification exigé est version **+ digest + intégrité**, pas le seul code HTTP |
| A11 | Récupération manuelle | après un échec simulé post-writes, exécuter la procédure du lot 7 **à la main** | Service sain sur données restaurées ; aucune restauration automatique ne s'est déclenchée |
| A12 | Verrous concurrents | seconde invocation locale et verrou distant déjà tenu | Garde locale avant SSH et verrou distant après connexion, vérifiés séparément (lot 0) |

---

## 5. Limites assumées

- **Pas de signature cryptographique des releases aujourd'hui** : `release.sh`
  publie sans signer. Un digest recalculé n'est une référence indépendante que
  si la reproductibilité et la fiabilité de la chaîne sont établies ; sinon
  l'authenticité reste un point ouvert.
- **Mono-instance SQLite** : pas de HA ; la fenêtre d'arrêt du lot 3 est réelle
  et doit être assumée.
- **z2mini n'est pas présumé jetable** : utiliser des fixtures isolées et ne
  pas affecter ses services ou données ; les scénarios ne sont pas exécutés ici.
- **Le trou `0016`** dans `migrations/` est documenté, pas corrigé : toute
  « correction » serait un changement de schema hors périmètre.
- **Aucune permission présumée** : sudoers, propriétés root, cgroup v2 — tout
  est à vérifier sur l'hôte cible le jour J ; ce plan ne garantit pas leur
  présence.
- **Ce document ne déploie rien** : pas de code, pas de script, pas de
  workflow modifié, pas de commit, pas de push, pas de secrets, pas de contact
  production/GitHub. `deploy.yml` reste désactivé.

---

## 6. Hors périmètre

- Réactiver ou modifier `.github/workflows/deploy.yml`.
- Tout changement de `scripts/*.sh`, de `src/`, de `migrations/`.
- Tout nouveau package, service systemd, ou dépendance.
- Toute exécution sur la production ou tout host autre que `c@z2mini`.
- Commit/push de ce document (laissé à l اپpréciation de l'utilisateur).
