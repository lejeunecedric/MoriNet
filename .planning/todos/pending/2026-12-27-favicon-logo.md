---
created: 2026-12-27
title: Favicon basée sur le logo
area: branding
status: pending
---

# Favicon basée sur le logo

## Demande

Le logo chargé dans l'application doit devenir la favicon du site : l'icône
affichée dans l'onglet du navigateur doit refléter le logo courant, et non une
icône statique ou absente.

## Critères d'acceptation

- Le logo présent est visible dans l'onglet du navigateur (favicon effective).
- Le remplacement du logo est visible sans cache périmé : après changement de
  logo, la nouvelle favicon apparaît sans intervention manuelle de vidage de
  cache.
- Lorsqu'aucun logo n'est chargé, conserver le comportement actuel ; vérifier
  au préalable si une icône par défaut existe.

## Tests à prévoir

- Formats d'image : PNG, JPEG et WebP en entrée du logo.
- Pages concernées : accueil, admin, login, et coffres selon faisabilité à
  vérifier (certaines pages ou contextes peuvent ne pas permettre une favicon
  dynamique).
- Tests navigateur : vérification visuelle de l'onglet sur les navigateurs
  cibles.
- Tests de non-régression : le fallback et les pages sans logo ne doivent pas
  être affectés.
- Sécurité image : validation du type MIME, de la taille et du contenu des
  images chargées (protection contre les uploads malveillants).

## Choix technique (non tranché)

Deux options restent ouvertes, à arbitrer lors de l'implémentation :

1. **URL du logo** : servir directement l'URL du logo chargé comme favicon
   (lien `<link rel="icon">` pointant vers la ressource existante).
2. **Conversion** : générer une version convertie/redimensionnée du logo
   (format et dimensions adaptés à une favicon) au moment du chargement.

## Hors périmètre

Aucun code, test, déploiement en production, commit ou autre fichier n'est
réalisé dans le cadre de cette fiche.