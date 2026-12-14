---
phase: MORI-22-vault-ops
plan: 22-01
subsystem: database
tags: [sqlite, sqlx, migration, auto-refresh, dead-links, tdd]

# Dependency graph
requires:
  - phase: 18-okf-conformance
    provides: "okf_json opaque-TEXT blob column pattern (migration 0013) that dead_links_json mirrors"
  - phase: 21-okf-misses
    provides: "clip-at-char-boundary convention (clip_miss_path) mirrored by set_auto_refresh_error"
provides:
  - "migration 0015_vault_ops.sql: four nullable vaults columns (auto_refresh_secs, last_auto_refresh, last_auto_refresh_error, dead_links_json)"
  - "Store auto-refresh accessors: set_auto_refresh_secs, auto_refresh_secs, mark_auto_refresh_ok, set_auto_refresh_error, last_auto_refresh, last_auto_refresh_error"
  - "Store::auto_refresh_due_slugs — scheduler due-query (D-04) for 22-02"
  - "Store dead-links accessors: set_vault_dead_links, vault_dead_links (D-10 okf mirror) for 22-04/22-05"
  - "MAX_AUTO_REFRESH_ERROR_CHARS = 500 bounded-error convention (T-22-03)"
affects: [22-02 auto_refresh_tick, 22-03 edit-form controls, 22-04 record_dead_links_scan, 22-05 stats report + banner, main.rs global sync loop skip]

# Tech tracking
tech-stack:
  added: []
  patterns:
    - "Additive nullable ALTER TABLE ADD COLUMN migration (0013 precedent), auto-registered by sqlx::migrate!"
    - "Opaque-TEXT blob columns validated in Rust at read sites, never in SQL (D-10)"
    - "Server-clock timestamps via SQLite datetime('now') TEXT; chronological text comparison in the due-query (D-04)"
    - "Char-safe clipping via chars().take (clip_miss_path convention, src/okf.rs:32)"

key-files:
  created:
    - migrations/0015_vault_ops.sql
  modified:
    - src/store.rs

key-decisions:
  - "Enabled <=> auto_refresh_secs > 0; NULL or 0 = disabled (D-02), locked by auto_refresh_due_slugs_semantics"
  - "mark_auto_refresh_ok stamps datetime('now') AND clears last_auto_refresh_error in one UPDATE (D-06)"
  - "Error messages clipped to 500 chars at a char boundary before storage (T-22-03)"
  - "dead_links_json is opaque TEXT in the store layer; serde validation deferred to read sites (D-10)"

patterns-established:
  - "vault-ops state lives as nullable columns on vaults; NULL = never set/scanned, no sentinel values"

requirements-completed: [OPS-01, OPS-02]

# Metrics
duration: ~25min
completed: 2026-12-14
---

# Phase 22 Plan 22-01: vault-ops storage foundation Summary

**Migration 0015 adds four nullable vaults columns (auto-refresh state + dead-links blob) with TDD-covered Store accessors, a char-safe 500-char error clip, and the SQL due-query the Phase 22 scheduler builds on.**

## Performance

- **Duration:** ~25 min
- **Started:** 2026-12-14T19:35Z (approx.)
- **Completed:** 2026-12-14T20:00Z
- **Tasks:** 2
- **Files modified:** 2 (1 created, 1 modified)

## Accomplishments
- `migrations/0015_vault_ops.sql`: four additive nullable `ALTER TABLE vaults ADD COLUMN` statements (auto_refresh_secs INTEGER, last_auto_refresh TEXT, last_auto_refresh_error TEXT, dead_links_json TEXT); auto-registered by `sqlx::migrate!`, zero data loss (T-22-01)
- Nine new Store methods + `MAX_AUTO_REFRESH_ERROR_CHARS` constant, all sqlx-bind-parameter SQL (no `format!`), mirroring the `set_vault_okf`/`vault_okf` accessor pattern
- `auto_refresh_due_slugs`: due = `secs > 0 AND (last_auto_refresh IS NULL OR last_auto_refresh <= datetime('now', '-' || auto_refresh_secs || ' seconds'))`, ORDER BY slug — text comparison is chronological because both sides are SQLite-generated UTC strings (D-04)
- 7 new tests (TDD: written first, observed red via compile errors, then implemented to green); full suite 633 passed / 0 failed / 4 ignored (baseline 626 + 7)

## Task Commits

Pending — the orchestrator commits after independent verification (executor constraint: no git write commands).

1. **Task 1: Migration 0015 + auto-refresh accessors + due query (D-02, D-04, D-06)** — uncommitted
2. **Task 2: dead-links accessors + additive-migration integrity tests (D-10)** — uncommitted

## Files Created/Modified
- `migrations/0015_vault_ops.sql` (created) — four additive nullable vaults columns with Phase 22 / OPS-01 / OPS-02 / D-02 / D-10 header
- `src/store.rs` (modified) — `MAX_AUTO_REFRESH_ERROR_CHARS`; accessors `set_auto_refresh_secs`, `auto_refresh_secs`, `mark_auto_refresh_ok`, `set_auto_refresh_error`, `last_auto_refresh`, `last_auto_refresh_error`, `auto_refresh_due_slugs`, `set_vault_dead_links`, `vault_dead_links`; new test module `vault_ops_tests` (7 tests)

## Decisions Made
- None beyond the plan — followed plan as specified (D-02/D-04/D-06/D-10 implemented verbatim)

## Deviations from Plan

### Additive (non-blocking)
**1. Extra schema-shape test `vault_ops_migration_adds_columns`**
- **Found during:** Task 1 (test writing)
- **Issue:** Plan named 4 auto-refresh tests; the nullable/additive column contract (must_haves truth 1) had no direct lock
- **Fix:** Added one PRAGMA-based shape test mirroring the Phase 18 `okf_migration_adds_column` precedent (7 tests total instead of 6)
- **Verification:** passes in `cargo test --lib`; full suite green

**2. Task 2 accessors implemented in the same edit as Task 1**
- **Found during:** Task 1 implementation
- **Issue:** `set_vault_dead_links`/`vault_dead_links` landed in the same accessor patch as the auto-refresh methods (single contiguous block after `vault_okf`) rather than a separate Task 2 edit
- **Fix:** Task 2's tests (`vault_dead_links_roundtrips`, `vault_dead_links_columns_are_independent`) were still written and run before the acceptance verification; both pass. No functional difference — same file, same pattern
- **Impact on plan:** none; storage contract identical

**Total deviations:** 2 (1 additive test, 1 edit-ordering)
**Impact on plan:** No scope creep; all acceptance criteria met.

## Issues Encountered
- Patch-tool linter emitted bogus E0670 "async fn in Rust 2015" noise on every edit — known false positive (project is Rust 2021+ edition); cargo/clippy are the verdict and both are clean
- `cargo fmt --check` initially flagged the multi-line `set_auto_refresh_secs` signature; resolved by running `cargo fmt` (fmt now clean)

## User Setup Required
None - no external service configuration required.

## Next Phase Readiness
- 22-02 (auto_refresh_tick) can call `auto_refresh_due_slugs` + `mark_auto_refresh_ok`/`set_auto_refresh_error` directly
- 22-03 (Edit form) can read/write `auto_refresh_secs` and render `last_auto_refresh`/`last_auto_refresh_error`
- 22-04/22-05 can use `set_vault_dead_links`/`vault_dead_links` as the okf_json mirror; write-bounding (200-entry cap) is 22-04's job per D-09
- No blockers

---
*Phase: MORI-22-vault-ops*
*Completed: 2026-12-14*