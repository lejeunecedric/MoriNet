# Prochaines étapes

## État des lieux

- Source `main` : Cargo 1.6.2 ; voir les releases GitHub pour les binaires publiés.
- Phase 21 et code Phase 22 sur main. UAT 22 historique local sur fixture isolée : 15/15 ; 686 tests historiques, 4 ignorés ; validators absents.
- Branche locale principale sale et en retard.
- Phase 23 (offline) partiellement commencée dans le worktree principal, non publiée et inachevée ; service worker absent, donc non livrée ; plan v7 présent uniquement dans le worktree principal. Du code existe déjà : ne pas repartir de zéro.

## Actions ordonnées

1. **Rapprocher et isoler le travail offline (Phase 23)**
   - Comparer les changements non commités avec `origin/main`, y compris les migrations déjà appliquées ; conserver leur historique et leurs checksums.
   - Critère : plan de migration compatible avec les bases existantes, testé sur des copies isolées, sans collisions ni modification des migrations appliquées.

2. **Finir le cache des pages visitées**
   - Autorisation propriétaire + opt-in lecteur par vault, désactivé par défaut.
   - Critère : cache limité aux pages et ressources autorisées, parcours et exclusions vérifiés dans un vrai navigateur, derrière opt-in explicite et désactivé par défaut.

3. **Profil navigateur — acte le choix utilisateur et documente le risque**
   - Choix acté : 1 profil navigateur par personne ; aucune garantie de séparation des comptes dans un profil.
   - Critère : avertissement documenté sur le risque données locales / révocation.

4. **Phase 24 — téléchargement complet**

5. **Phase 25 — doc OKF 0.3 (issue 18)**
   - Ne pas proclamer cette étape terminée.

## Tâches en attente / candidates

- [Favicon / logo](todos/pending/2026-12-27-favicon-logo.md).
- [Passe de configuration impeccable.style](todos/pending/2026-12-28-impeccable-configuration.md).
- Page de connexion générique non brandée : amélioration candidate, non planifiée.

## Contraintes de vérification

- Tests et compilation sur `c@z2mini` ; tests navigateur sur des données isolées.
