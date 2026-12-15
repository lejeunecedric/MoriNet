---
plan: "22-05"
phase: 22
name: dead-links-report-surfaces
status: complete
completed: "2026-12-15"
requirements-completed: [OPS-02]
tech-tracking:
  rust: "1.5.0 (unchanged — zero new Cargo deps, T-22-28)"
  tests: "686 passed / 0 failed / 4 ignored (baseline 673 + 13 new)"
key-files:
  - "src/server.rs — vault_stats 'Dead links' section (defensive serde, escape-locked, #dead-links anchor) + dead_links_banner_html + inject_vault_chrome 4th parameter (banner pass, independent of chrome) + serve_vault_file owner-gated banner fetch + 13 tests"
key-decisions:
  - "D-08/D-10: the stats section renders from the STORED dead_links_json only — never re-scan at render; NULL or unparseable → section omitted entirely (the okf_line T-18-03 defensive-serde pattern), never a panic, never a 500"
  - "D-11 mechanism (planner decision c): the banner is gated on the serve-path AccessibleVault's `personal` flag — one indexed point query on the hot path, owner views only; readers/sharees skip the fetch ENTIRELY (no role_for query). ACCEPTED LIMITATION (documented per plan): an admin viewing a non-personal-scope vault gets the stats report but NOT the banner — mirrors the stats owner-panel audience"
  - "FLAGGED (Phase 19 D-03): the banner introduces new visual styling — implemented as ONE inline-styled element (`#morinet-dead-links`, mdBook theme CSS variables + fallbacks), ZERO assets/*.css edits, also avoiding the stale include_str! rebuilt-converted-vault problem. An Impeccable pass should review the styling; if it rejects it, the PRE-APPROVED D-11 fallback is: drop the chrome banner and render the notice at the top of the stats Dead links section using existing panel classes"
  - "Banner pass is INDEPENDENT of the chrome pass: it runs on ALL vault HTML pages including converted pages that hit the PASS-1 chrome early-return (mirrors the PASS-2 display-options contract); no <body> tag → skip defensively, never panic; non-HTML serve branches pass None"
  - "T-22-23 escape gate: every interpolated report string (target/page/kind) goes through html_escape in the stats section; the banner carries NO link targets — only the numeric total + the escaped slug"
  - "T-22-27 audience: the sharee early-return (`if !(entry.personal || is_admin)`) structurally precedes the Dead links section — sharee views cannot reach it (locked by sharee_stats_hide_dead_links); the banner is gated on vault.personal (locked by vault_chrome_banner_reader_absent)"
patterns-established:
  - "owner-gated serve-path fetch: a per-request point query gated on AccessibleVault.personal before the serve branches, threaded into inject_vault_chrome as Option<&str> — the pattern any future owner-only chrome element should follow"
---

# Phase 22 / Plan 22-05 Summary — dead-links report surfaces (wave 5, FINAL)

## Performance

- Full suite: **686 passed / 0 failed / 4 ignored** in ~26s (baseline 673 + 13 new tests).
- `cargo test --lib dead_links`: 23 passed / 0 failed (19 pre-existing 22-04 tests + 4 new stats-section tests matched by the filter).
- `cargo test --lib chrome_banner`: 6 passed / 0 failed (all new, one filter runs the whole set).
- `cargo test --lib display_options`: 9 passed / 0 failed (incl. the updated early-return regression test).
- `cargo test --lib stats_`: 25 passed / 0 failed (6 new + pre-existing stats tests UNMODIFIED, incl. `stats_shows_wiki_changes_section`).
- `scripts/check.sh`: **check: OK** (fmt + clippy -D warnings + tests + OKF validators + release build ~57s) — ROADMAP Phase 22 success criterion 5.
- `git diff --stat -- 'assets/*.css'`: EMPTY (zero stylesheet edits).
- `cargo clippy --all-targets -- -D warnings`: clean. `cargo fmt --check`: clean. `cargo build --release`: succeeded.

## Accomplishments

1. **Task 1 — Statistics "Dead links" section (D-08, D-10):** in `vault_stats`, AFTER the Wiki changes section and inside the owner panel (the sharee early-return structurally precedes it): `store.vault_dead_links(&slug)` → `.ok().flatten()` → defensive serde → on None (never scanned OR unparseable) render NOTHING, exactly like `okf_line`. Renders `<h2 id="dead-links">Dead links</h2>` (the banner deep-link target); total == 0 → "No dead links found (scanned {date})." with `epoch_secs_to_utc_date(report.scanned_at)`; total > 0 → "{total} dead link(s) found (scanned {date})." + Target|Page|Kind table with EVERY value through `html_escape`, plus "+{n} more not shown." when total > links.len(). Zero new CSS — reuses the Wiki-changes h2/table/p conventions.
2. **Task 2 — Chrome banner (D-11, FLAGGED Phase 19 D-03):** `dead_links_banner_html(slug, total)` builds ONE inline-styled `<div id="morinet-dead-links">` (theme CSS variables `--sidebar-bg`/`--fg`/`--table-border` with fallbacks, modest padding/border-bottom, 14px) linking to `/vault/{slug}/stats#dead-links`; the slug goes through `html_escape`, total is a usize — NO user-controlled strings, NO link targets. `inject_vault_chrome` gained a 4th parameter `dead_links_banner: Option<&str>`; the banner pass inserts immediately after the first `<body...>` opening tag and is INDEPENDENT of the chrome pass (runs on converted pages that hit the PASS-1 early-return; no `<body>` → skip, never panic). `serve_vault_file` fetches the report ONLY inside the `vault.personal` branch (readers/sharees skip the fetch entirely); parse failure or total == 0 → no banner. Both call sites updated; the one pre-existing test call site updated to the new signature.
3. **TDD:** RED first — the 13 new tests failed to compile against the 3-arg `inject_vault_chrome` / missing `dead_links_banner_html` (the documented RED state); after the implementation all pass. Synthetic fixtures only (`dl_report_json` hand-built D-10 JSON seeded via `set_vault_dead_links`; `seed_banner_vault` creates temp-dir personal vaults) — the real data/ repos and data/morinet.db are never touched.
4. **to_bytes cap audit (repo-skill gotcha):** audited ALL 42 `to_bytes(` call sites in the test module. The serve-path vault-page reads use `body_text` (65536) or `1 << 20`; every 8192/16384/32768 cap belongs to a non-vault page (index / admin / invite / reset / webdav / api) that never passes through `serve_vault_file` and can never see the banner (~300 bytes). NO stale caps — nothing to bump.

## Task Commits

Not committed — orchestrator commits after independent verification. Wave convention: `feat(22): wave 5 — dead-links report surfaces (stats section + owner-gated chrome banner; 13 TDD tests, 686 passed / 0 failed / 4 ignored)`.

## Files Created/Modified

- MODIFIED: `src/server.rs` (+dead_links_banner_html, +inject_vault_chrome 4th param/banner pass, +serve_vault_file owner-gated fetch, +vault_stats Dead links section, +13 tests)
- CREATED: this SUMMARY (plan `<output>` requirement)
- NO other source files touched; zero new Cargo deps; zero assets/*.css edits; no PLAN/CONTEXT files modified.

## Decisions Made

- **Banner gate = `vault.personal`, not `personal || is_admin`:** the plan locked decision (c) — mirrors the stats owner-panel audience WITHOUT a hot-path role_for query. The accepted consequence (admin on a non-personal-scope vault: report yes, banner no) is documented here per the plan and locked in code comments at the fetch site.
- **Banner pass placed between PASS 1 and PASS 2** in `inject_vault_chrome`: it must run even when PASS 1 skips (converted pages), and placing it after the chrome injection means the chrome assets are never inside the banner insertion point. The `<body>` search is a simple `find("<body")` + next `>` — no regex, defensive on malformed HTML.
- **Stats section reuses the Wiki-changes conventions verbatim** (h2 + table + p, empty-state p) so the zero-new-CSS rule holds for the report itself; only the banner carries inline styles (the flagged D-03 deviation, pre-acknowledged by the orchestrator for checker W4).
- **Overflow note wording** is exactly "+{n} more not shown." per the plan; `total` always shows the TRUE count ("{total} dead link(s) found").

## Deviations from Plan

- **Baseline note:** the plan text says "baseline 626"; the orchestrator-verified wave-4 baseline is 673. 673 + 13 new = 686. ✓
- **Stale line refs:** the plan's anchors (vault_stats :2910, Wiki changes :3122-3200, inject_vault_chrome :849, call sites :915/:931, MDBOOK_PAGE :8961, early-return test :9040, stats test :8098) had all drifted; anchors were re-grepped before editing (vault_stats :3029, inject_vault_chrome :849→unchanged region, MDBOOK_PAGE :10020, etc.). Same code, shifted lines.
- **to_bytes cap audit found NOTHING to bump** (the plan said "bump any cap the banner could exceed"): every small cap is on a non-vault page — documented above rather than performing cosmetic bumps.
- All plan-named tests exist and pass under the plan's exact names: `stats_shows_dead_links_section`, `stats_dead_links_section_escapes_target`, `stats_dead_links_clean_state`, `stats_dead_links_absent_when_never_scanned`, `stats_dead_links_unparseable_renders_nothing`, `stats_dead_links_overflow_note`, `sharee_stats_hide_dead_links`, `vault_chrome_banner_inserted_after_body`, `vault_chrome_banner_survives_early_return`, `vault_chrome_banner_skipped_without_body_tag`, `vault_chrome_banner_owner_sees`, `vault_chrome_banner_reader_absent`, `vault_chrome_banner_clean_vault_absent`.

## Issues Encountered

- One test-side compile error during RED: `"<html>…".into_bytes()` on a `&str` literal — fixed with `.to_string()` before GREEN.
- Patch-tool Rust linter emitted bogus `E0670` ("async fn not permitted in Rust 2015") on every Rust edit — known false positive (linter compiles without the Cargo edition); `cargo clippy --all-targets -- -D warnings` is the verdict and is clean.
- `cargo fmt` applied after the GREEN pass; `--check` clean on the final tree.

## Impeccable Pass Flag (Phase 19 D-03 — REQUIRED RECORDING)

The chrome banner (`#morinet-dead-links`) introduces NEW VISUAL STYLING implemented as ONE inline-styled element with mdBook theme CSS variables + fallbacks (`var(--sidebar-bg, #fff3cd)` background, `var(--fg, #856404)` text, 8px/16px padding, 1px border-bottom, 14px). This was deliberately chosen over a stylesheet edit: ZERO assets/*.css files were touched (`git diff --stat -- 'assets/*.css'` is empty), which also avoids the stale `include_str!` rebuilt-converted-vault problem (a CSS change would not reach already-built books until re-refresh). **An Impeccable pass should review the banner styling.** If the pass rejects it, the PRE-APPROVED D-11 fallback is: drop the chrome banner entirely and render the notice at the top of the stats Dead links section using existing panel classes.

## User Setup Required

None (user_setup: []). Manual UAT is human/post-deploy per the plan (closes ROADMAP criteria 3-5): refresh a B3Wiki-style vault with a malformed `[[comparisons/...|alias]]` link → build succeeds → Statistics shows the Dead links section with the malformed entry → the banner appears on /vault/{slug}/ and deep-links to #dead-links; enable 1-minute auto-refresh → scheduled runs appear in Wiki changes and refresh the report; disable → runs stop.

## Next Phase Readiness

- Phase 22 is COMPLETE: OPS-01 (auto-refresh, waves 2-3) + OPS-02 (scanner wave 4, surfaces wave 5) are both shipped; the visible half of criterion 3 (the owner SEES the report) lands here.
- The report audience contract for future surfaces: stats section = owner panel (`personal || is_admin`), banner = `personal` only — any new owner-only chrome element should follow the `AccessibleVault.personal` gate pattern established in `serve_vault_file`.
- If the Impeccable pass touches the banner, only `dead_links_banner_html` + the banner pass in `inject_vault_chrome` change; the stats section and all 13 tests are styling-independent (they assert on structure/escaping/audience, not appearance).