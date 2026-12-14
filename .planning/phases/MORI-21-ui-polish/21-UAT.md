---
status: uat_complete
phase: 21-ui-polish
source: [21-01-SUMMARY.md, 21-02-SUMMARY.md, 21-03-SUMMARY.md]
started: 2026-11-22T17:50:00Z
updated: 2026-12-13T23:30:00Z
---

## Current Test

number: null
name: (all tests complete)
expected: |
  UAT complete — 4/4 passed, 0 issues, 0 gaps.
awaiting: user acceptance / phase close

## Tests

### 1. OKF badge expands its detail
expected: Clicking the OKF badge pill on a scanned vault card expands a detail panel (version, concept ratio, index/log status, scan date, capped non-conformant list); clicking again collapses; card layout intact.
result: pass
note: |
  First attempt surfaced a visual issue ("pb de look"): pill squeezed by
  the flex row, text wrapped into an egg shape. Fixed in 764c9b0
  (nowrap + flex-shrink:0 + row flex-wrap), re-verified by screenshot.

### 2. Looks picker applies and persists a palette
expected: Opening a vault book, opening the theme popup shows a "Looks" section with 5 palettes. Picking one restyles the book immediately, the choice survives reload and navigation, and the picked item is marked current (aria-current). The mdBook theme value stays valid (no "morinet-looks-" corruption).
result: pass
note: |
  Verified live on /vault/b3wiki/ (SCHEMA.html) with a real authenticated
  browser session. Theme popup (#mdbook-theme-list) shows a "Looks" header
  + exactly 5 MoriNet palettes (morinet-looks-light/navy/rust/coal/ayu,
  labels Light/Navy/Rust/Coal/Ayu) inserted before mdBook's own themes.
  Picking Navy: localStorage['mdbook-theme']='navy' (valid mdBook value, NOT
  'morinet-looks-navy' — stopPropagation fix holds, no corruption);
  <html class> flips light→navy, page bg → rgb(22,25,35) dark navy (screenshot
  confirmed). aria-current="true" lands on morinet-looks-navy. Choice survives
  reload AND navigation to a different page (SCHEMA.html stays navy). mdBook's
  native picker also reflects the selection (writes mdBook's own key).
  Built book theme JS confirmed identical to assets/zoom.js (no stale build).

### 3. Vault Edit form realignment
expected: On /vault/{slug}/edit, the Theme selector sits on its own row below the "allow…" checkboxes, and the Save button renders directly below the Theme field.
result: pass
note: |
  Verified live on /vault/b3wiki/edit (admin session). Bounding boxes:
  Name+Source URL row top=147; the two "allow…" checkboxes share a row at
  top=227; Theme (select[name=theme], class field-wide, options
  auto/light/navy/rust/coal/ayu) occupies its OWN full-width row at top=261,
  below the checkboxes; Save is the form's last child at top=340, directly
  under Theme (theme.bottom=328, gap=12px). Screenshot confirms clean
  vertical flow with no overlap or cramping. D-06 realignment holds.

### 4. User docs describe the new behaviors
expected: In the MoriNet docs book (Sharing and Roles page), the OKF badge click-to-expand behavior and the "Looks" palette picker are documented.
result: pass
note: |
  Verified on the live served docs book /vault/morinet-docs/sharing-and-roles.html
  (HTTP 200, title "Sharing & roles - MoriNet Documentation"). Both behaviors
  present: (1) Looks — "the book menu's theme popup has a Looks section with the
  mdBook palette (light, navy, rust, coal, ayu). The choice is remembered in the
  visitor's own browser and wins over the vault's default theme…"; (2) OKF badge —
  "Clicking the badge expands the detail: version, concepts ratio, index.md/log.md
  presence, scan date, and the list of non-conformant files (capped, with '+N
  more')…". Source docs/morinet-docs/src/sharing-and-roles.md lines 90-94 & 107-112.

## Summary

total: 4
passed: 4
issues: 0
pending: 0
skipped: 0

## Gaps

[none yet]
