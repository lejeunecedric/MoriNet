---
created: 2026-12-28
title: Passe Impeccable sur les pages de configuration
area: configuration
status: pending
---

# Passe Impeccable sur les pages de configuration

## Demande

Le projet souhaite une passe de qualité avec [https://impeccable.style/](https://impeccable.style/)
sur les pages de configuration de l'application. Cette passe est **demandée,
pas encore réalisée** : la présente fiche ouvre le sujet, elle n'en déclenche
pas l'exécution.

Le périmètre exact des pages concernées **doit être inventorié au préalable** :
lister toutes les pages admin/paramètres existantes avant toute intervention.

La démarche attendue, une fois le périmètre inventorié :

1. **Inventaire** : recenser exhaustivement les pages admin/paramètres.
2. **Critique / audit** : évaluer chaque page sur les axes ergonomie,
   hiérarchie visuelle, formulaires, responsive, navigation clavier et
   accessibilité, ainsi que la lisibilité de tous les presets clair/sombre.
3. **Amélioration cohérente** : proposer des correctifs alignés sur le design
   existant, sans rupture de style.

Contraintes fortes : préserver le branding, les langues, les données et les
fonctionnalités existantes. Aucune régression de permissions n'est acceptable.

## Critères d'acceptation

- L'inventaire complet des pages admin/paramètres est produit et relu avant
  toute modification.
- Chaque page inventoriée fait l'objet d'un audit documenté (ergonomie,
  hiérarchie, formulaires, responsive, clavier/accessibilité, presets
  clair/sombre).
- Les améliorations proposées sont cohérentes avec le design existant ;
  branding, langues et presets restent préservés.
- Tests navigateur sur **fixtures isolées** : chaque amélioration est vérifiée
  dans un environnement de test séparé, sans toucher aux données réelles.
- Parcours **sauvegarder / recharger** validé sur chaque formulaire modifié :
  la sauvegarde persiste, le rechargement restaure l'état attendu.
- Aucune régression de permissions : les contrôles d'accès existants
  fonctionnent à l'identique après la passe.
- Lisibilité vérifiée sur **tous** les presets clair et sombre.
- Navigation clavier et accessibilité vérifiées sur les pages modifiées.

## Tests à prévoir

- Tests navigateur sur fixtures isolées (jamais sur les données de production).
- Parcours sauvegarder/recharger pour chaque formulaire concerné.
- Vérification visuelle de tous les presets clair/sombre.
- Vérification clavier (tab order, focus visible) et accessibilité.
- Tests de non-régression des permissions sur les pages modifiées.
- Tests et compilation **uniquement sur c@z2mini** : aucune exécution sur un
  autre poste.

## Hors périmètre

- Aucun code, test, compilation ou commit n'est réalisé dans le cadre de cette
  fiche ; elle est référencée dans l'index des tâches en attente.
- La passe Impeccable elle-même n'est pas lancée : pas d'installation de
  l'outil, pas d'exécution, pas de décision de version à ce stade.
- `creds.md` ne doit pas être lu dans le cadre de cette fiche.
- Aucun git, aucun test, aucune compilation ne sont effectués ici.