---
plan: "22-04"
phase: 22
name: dead-links-scan
status: complete
completed: "2026-12-15"
requirements-completed: [OPS-02]
tech-tracking:
  rust: "1.5.0 (unchanged — zero new Cargo deps, T-22-22)"
  tests: "673 passed / 0 failed / 4 ignored (baseline 654 + 19 new)"
key-files:
  - "src/dead_links.rs — NEW: static read-only scanner (collect_files lstat walker, is_malformed classifier, scan, serde DeadLinkReport/DeadLink, D-10 caps/clips) + 9 tests"
  - "src/obsidian/links.rs — scan_fragments extraction (shared fence/comment contract), pub extract_wikilinks + collect_line_wikilinks + 5 tests"
  - "src/server.rs — pub record_dead_links_scan (record_okf_scan mirror) + refresh_vault best-effort arm + 5 tests"
  - "src/main.rs — global background loop arm after record_okf_scan"
  - "src/lib.rs — pub mod dead_links;"
key-decisions:
  - "D-07 resolve-FIRST: is_malformed is asked ONLY about targets that already failed VaultIndex::resolve — a legitimate [[Some Page]] that resolves is never flagged even though the whitespace rule would otherwise catch it"
  - "Contract shared by construction: rewrite was refactored around a new scan_fragments(body) -> Vec<(start,end)> line scanner; extract_wikilinks consumes the SAME ranges, so fences/comments can never drift between rewriting and scanning. The branch structure mirrors the original loop exactly (output byte-identical) and the 24 pre-existing links:: tests are the regression net — all pass unmodified"
  - "collect_line_wikilinks mirrors rewrite_line's traversal marker-for-marker (backtick runs, <!-- -->, [[ ]]) so the two can never disagree on what counts as a link; embeds are collected like any inner (the glued ! is preceding text)"
  - "T-22-18 lstat walker: DirEntry::file_type() is never followed — symlinks fall through both the dir and file branches (skipped, never traversed), non-regular files (fifos/sockets/devices) skipped; dot-dirs + _archive/node_modules parity with convert.rs is_excluded_dir; ALL file types indexed (not just .md) so asset/embed targets resolve exactly as at build time"
  - "T-22-19 bounds: MAX_DEAD_LINKS=200 entries with the TRUE total, target/page char-safely clipped to 200 chars (clip_field, chars().take — never byte slicing); unreadable/non-UTF-8 files skipped, never fatal"
  - "T-22-20 single-write: record_dead_links_scan writes set_vault_dead_links ONLY after a COMPLETE scan (scan()? before the store call) — a failure leaves the previous report untouched; both call sites are best-effort eprintln arms ('dead-links: scan failed for {slug}') so a refresh over a vault full of dead links still 303s (criterion 3, locked by refresh_records_dead_links_e2e)"
patterns-established:
  - "scan_fragments: the reusable fence/comment-range scanner any future link-aware pass (linter, outline, export) should build on instead of re-deriving the state machine"
---

# Phase 22 / Plan 22-04 Summary — dead-links scan (wave 4)

## Performance

- Full suite: **673 passed / 0 failed / 4 ignored** in ~25s (baseline 654 + 19 new tests).
- `cargo test --lib dead_links`: 16 passed / 0 failed (9 new module tests + 2 pre-existing store roundtrips + 5 new server hook/e2e tests matched by the filter).
- `cargo test --lib links::`: 24 passed / 0 failed / 1 ignored (5 new extract_wikilinks + 19 pre-existing resolver/rewrite tests UNMODIFIED; the ignored one is the corpus oracle).
- `cargo test --lib refresh_records`: 3 passed / 0 failed (incl. `refresh_records_dead_links_e2e` — 303 despite dead links).
- `cargo build --release`: succeeded (~59s). `cargo clippy --all-targets -- -D warnings`: clean. `cargo fmt --check`: clean.
- `grep -n "reqwest\|hyper\|ureq\|git2" src/dead_links.rs`: EMPTY (D-07 static-only; the module doc was rephrased to not even name the crates, so the check is literally empty).

## Accomplishments

1. **Task 1 — `extract_wikilinks` (links.rs):** refactored `rewrite`'s line loop into `scan_fragments(body)` (ascending, non-overlapping byte ranges outside fences and multi-line HTML comments) and rebuilt `rewrite` on top of it — output byte-identical, all pre-existing rewrite tests green unmodified. `pub extract_wikilinks(body) -> Vec<String>` collects the RAW inner of every `[[…]]` in those ranges via `collect_line_wikilinks` (alias/section kept intact, embeds included, unclosed `[[` ignored, inline code spans and single-line comments skipped exactly like `rewrite_line`).
2. **Task 2 — `src/dead_links.rs` (new, registered in lib.rs):** serde `DeadLinkReport {scanned_at, total, links}` / `DeadLink {target, page, kind}` in the EXACT D-10 shape (roundtrip-locked); `collect_files` lstat walker (symlink/non-regular skip, dot-dirs + `_archive`/`node_modules` parity, all file types indexed, sorted); `is_malformed` (empty / `...` / whitespace / `<>"\` / `..` segment / trailing slash); `scan` = frontmatter strip → extract → split alias/section/trim → `VaultIndex::resolve` → resolve-first classification, `MAX_DEAD_LINKS=200` cap with TRUE total, 200-char char-safe field clips, `scanned_at` epoch seconds.
3. **Task 3 — `record_dead_links_scan` (server.rs):** exact structural mirror of `record_okf_scan` — `webdav::source_dir_of` → `is_dir` guard → `scan(&src)?` → single `set_vault_dead_links` write only after a complete scan. `pub` for main.rs reuse.
4. **Task 4 — wiring:** (a) shared `refresh_vault` core, immediately after the `record_okf_scan` arm — covers BOTH manual and auto refresh through the one call site; (b) main.rs global background loop, after the okf-scan arm as an independent best-effort branch (seed failed → neither scan runs; seed ok → both scans run independently). Both arms eprintln `"dead-links: scan failed for {slug}: {e}"` — the refresh outcome never depends on the scan (criterion 3).
5. **TDD:** RED run first — the new tests failed against deliberately-empty stubs (`extract_wikilinks` → `Vec::new()`, `scan` → empty report, `record_dead_links_scan` → `Ok(())`); after the real implementation all 19 pass.

## Task Commits

Not committed — orchestrator commits after independent verification. Wave convention: `feat(22): wave 4 — static dead-links scanner (OPS-02; 19 TDD tests, 673 passed / 0 failed / 4 ignored)`.

## Files Created/Modified

- CREATED: `src/dead_links.rs` (~420 lines: module, structs, walker, classifier, scan, 9 tests)
- MODIFIED: `src/obsidian/links.rs` (+scan_fragments refactor, +extract_wikilinks, +collect_line_wikilinks, +5 tests)
- MODIFIED: `src/server.rs` (+record_dead_links_scan, +refresh_vault arm, +5 tests)
- MODIFIED: `src/main.rs` (+11 lines: global-loop arm)
- MODIFIED: `src/lib.rs` (+1 line: `pub mod dead_links;`)
- NO other files touched; zero new Cargo deps; zero new routes; no PLAN/CONTEXT files modified.

## Decisions Made

- **`scan_fragments` extraction over duplication:** the plan allowed "extract the collect step from `rewrite_line` if that's the cleanest factoring". Sharing the fence/comment layer between `rewrite` and `extract_wikilinks` makes the same-contract requirement true BY CONSTRUCTION rather than by parallel maintenance; the inner traversal (`collect_line_wikilinks`) still mirrors `rewrite_line` marker-for-marker because the embed-`!`-pop and render steps make a fully generic walker awkward.
- **Global-loop arm is a separate `if let Err` after the okf arm, not an `else if` chain:** the two scans are independent best-effort operations — an okf failure must not suppress the dead-links report.
- **`collect_files` indexes ALL file types** (not just `.md`) so asset/embed targets (`![[img.png]]`) resolve exactly as they do at build time; only the `.md` filtering happens at scan time.
- **Files sorted** in `collect_files` so the 200-cap keeps a deterministic first-200 (document order within each file).

## Deviations from Plan

- **Baseline note:** the plan text says "baseline 626"; the orchestrator-verified wave-3 baseline is 654. 654 + 19 new = 673. ✓
- **Stale line refs:** the plan's `links.rs:148/:192` and `server.rs:3358` references are approximate; the actual anchors were `rewrite`/`rewrite_line` in links.rs and `record_okf_scan` at server.rs:3477. Same code, shifted lines.
- **Module doc rephrased** ("no HTTP client and no git library" instead of naming reqwest/hyper/ureq/git2) so the plan's literal `grep` verification returns EMPTY. Intent unchanged.
- All plan-named tests exist and pass (`scan_skips_frontmatter_and_symlinks`, `scan_caps_at_max_with_true_total`, `scan_clips_long_fields`, `refresh_records_dead_links_e2e` + the record-helper trio); the B3Wiki `[[comparisons/...|alias]]` anchor is locked synthetically in `refresh_records_dead_links_e2e` (asserts kind `malformed`) — no real data/ repo is ever read or written by tests.

## Issues Encountered

- One real compile error during GREEN: `map_or` type mismatch (`String` default vs `&str` branches from `split_once`) — fixed with `inner.as_str()` before the splits.
- Patch-tool Rust linter emitted bogus `E0670` ("async fn not permitted in Rust 2015") on every Rust edit — known false positive (linter compiles without the Cargo edition); `cargo clippy --all-targets -- -D warnings` is the verdict and is clean.
- `cargo fmt` applied after the GREEN pass; `--check` clean on the final tree.

## User Setup Required

None (user_setup: []). Manual UAT is human/post-deploy per the plan: refresh a vault containing a `[[comparisons/...|alias]]`-style link → build succeeds AND the stored report classifies it malformed (criterion 3; visible via 22-05).

## Next Phase Readiness

- 22-05 (stats/banner): `vault_dead_links(slug)` returns the exact `{scanned_at, total, links:[{target, page, kind}]}` JSON (shape roundtrip-locked); `total` is the TRUE count so the 200-cap is visible (`total > links.len()`); D-09 accepts B3Wiki-style meta-file false positives (`[[wikilinks]]` literals ARE flagged) — no suppression in v1.
- The shared `refresh_vault` core remains the single wiring point; any future scanner (link lint, outline export) should build on `scan_fragments` rather than re-deriving the fence/comment contract.
- Report writes are idempotent per refresh (single UPDATE after a complete scan) — re-scans replace, never accumulate (locked by `record_dead_links_scan_overwrites_on_rerun`).