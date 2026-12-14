---
plan: "22-02"
phase: 22
name: auto-refresh-engine
status: complete
completed: "2026-12-14"
requirements-completed: [OPS-01]
tech-tracking:
  rust: "1.5.0 (unchanged — no new Cargo deps, T-22-11)"
  tests: "640 passed / 0 failed / 4 ignored (baseline 633 + 7 new)"
key-files:
  - "src/server.rs — pub refresh_vault core + thin refresh_my_vault handler + pub auto_refresh_tick + pub global_loop_skips predicate + 7 tests"
  - "src/main.rs — unconditional 60s scheduler spawn + D-01 skip guard in the global loop body"
key-decisions:
  - "D-05: ONE shared refresh core (refresh_vault) serves the HTTP handler and the scheduler — auto runs log wiki-changes with actor '' / forced false exactly like a manual Refresh"
  - "T-22-08: stage errors FLATTENED via map_err (not .context()) so the handler's plain {e} render is byte-identical to the pre-extraction strings under any underlying chain"
  - "D-04/D-06: sequential ticks (no join_all), per-vault error isolation; failure → eprintln + error column, last_auto_refresh NOT advanced → retry next tick"
  - "D-01: global loop skips opted-in vaults via the pure predicate global_loop_skips (checker W5 — locked by unit test)"
  - "D-03: source-less vaults skipped + logged, never written to the error column"
patterns-established:
  - "refresh_vault is the single call site where 22-04 adds the dead-links scan wiring"
  - "auto_refresh_tick(store, data_dir) -> usize is testable without AppState (scheduler logic lives in the lib, main.rs only spawns)"
---

# Phase 22 / Plan 22-02 Summary — auto-refresh engine (wave 2)

## Performance

- Full suite: **640 passed / 0 failed / 4 ignored** in ~24.5s (baseline 633 + 7 new tests).
- `cargo test --lib refresh`: 18 passed / 0 failed (3 new + 15 pre-existing, unmodified).
- `cargo test --lib auto_refresh`: 7 passed / 0 failed (3 tick tests + 4 from 22-01).
- `cargo test --lib global_loop_skips`: 1 passed / 0 failed.
- `cargo clippy --all-targets -- -D warnings`: clean. `cargo fmt`: applied, `--check` clean.
- `cargo build --release`: succeeded (~57s).

## Accomplishments

1. **Task 1 — shared refresh core (D-05):** extracted `pub async fn refresh_vault(store, data_dir, slug) -> anyhow::Result<PathBuf>` from `refresh_my_vault`. URL resolution (vault_source → git_remote_url fallback persisted best-effort via set_vault_source → bail with the EXISTING no-upstream string), name lookup (bail "unknown vault"), sync + build, seed_vault, best-effort record_vault_changes (only when HEAD moved) + record_okf_scan — all with the exact eprintln strings. `refresh_my_vault` is now ONLY the access gate ("access check failed: {e}", FORBIDDEN) + refresh_vault call + redirect/error mapping. Stage errors flattened with `map_err` into "refresh failed: {e}" / "could not register the refreshed book: {e}" (T-22-08 — `{e:#}` would over-render convert()'s context layers).
2. **Task 2 — scheduler (D-04/D-06):** `pub async fn auto_refresh_tick(store, data_dir) -> usize` — due query Err → eprintln + return 0 (never panic/wedge); per slug SEQUENTIALLY: vault_source pre-check (None → eprintln skip, no column writes, D-03; Err → eprintln + error record + continue), refresh_vault Ok → mark_auto_refresh_ok (eprintln on its Err), Err → eprintln + set_auto_refresh_error, last_auto_refresh NOT advanced → retry next tick. main.rs spawns it UNCONDITIONALLY (runtime-created vaults are DB-driven) in a sleep-first 60s loop.
3. **Global-loop skip (D-01):** top of the existing `for (slug, source, name) in &github_sources` body — `auto_refresh_secs(slug)` lookup (Err → unwrap_or(None) → proceed as today); skip decision extracted as pure `pub fn global_loop_skips(Option<i64>) -> bool` (true only for Some(s), s > 0) + unit test (checker W5).

## Task Commits

Not committed by the executor (orchestrator commits after independent verification). Working tree: `src/server.rs` + `src/main.rs` modified, nothing staged.

## Files Created/Modified

- Modified: `src/server.rs` (refresh core extraction + tick + predicate + 7 tests; two hunks: ~:3372 core, ~:5578 tests)
- Modified: `src/main.rs` (skip guard in global loop + unconditional scheduler spawn)
- Created: this summary

## Decisions Made

- **map_err flattening over .context()** (planner decision (a)): handler renders plain `{e}`; flattened messages reproduce today's strings byte-for-byte under ANY underlying chain. Locked by `refresh_error_stage_parity` (asserts both `{e}` and `{e:#}` starts_with "refresh failed: ").
- **Additive test `refresh_vault_direct_call_logs_changes`** (not in the plan's named list): locks D-05 actor ''/forced 0 at the direct-call level — the scheduler's exact call shape — not just through the HTTP handler. Same precedent as 22-01's additive test.
- **Additive coverage in `auto_refresh_tick_skips_disabled_and_fresh`**: a 4th vault (D: enabled + due + NO source) locks must-have #4 (D-03 skip, never an error-column write) inside the plan-named test rather than as a new test name.

## Deviations from Plan

- None functional. Two additive test efforts noted above (extra direct-call test; extra vault D in the skip test). All plan-named tests exist and pass; all pre-existing refresh tests pass UNMODIFIED (refresh_records_vault_changes, refresh_noop_records_nothing, refresh_pulls_the_latest_commit, locked_account_refresh_still_allowed, upload no-upstream assertions).
- Accepted limitation (checker W3, recorded as the plan directs): the tick's pre-check uses `vault_source` ONLY, not refresh_vault's git_remote_url fallback — a legacy vault (source_url NULL + git remote, pre-0006, never refreshed) is skipped by the scheduler though a manual Refresh would succeed. Narrow impact; mirror the fallback here and in the 22-03 gate if ever needed.
- Baseline note: the plan text says "baseline 626"; the orchestrator-verified wave-1 baseline is 633 (626 + 7 from 22-01). 633 + 7 new = 640. ✓

## Issues Encountered

- Patch-tool Rust linter emits bogus `E0670` ("async fn not permitted in Rust 2015") on every edit — known false positive (compiles without the Cargo edition); `cargo clippy --all-targets -- -D warnings` is the verdict and is clean.
- `cargo fmt --check` flagged line-wrapping in the new test code; `cargo fmt` applied, re-verified clean + full suite re-run green afterwards.

## User Setup Required

None (user_setup: []). Manual UAT is post-phase (needs the 22-03 UI to set the schedule): enable auto-refresh on a git vault with a 1-minute interval → within ~2 minutes a wiki-changes entry appears WITHOUT pressing Refresh; break the upstream → error surfaces in last_auto_refresh_error and the vault keeps serving.

## Next Phase Readiness

- 22-03 (UI): the Edit-form schedule field writes `auto_refresh_secs`; the D-03 skip + W3 legacy-vault limitation above is the one UX edge to keep in mind for the source-less case.
- 22-04 (dead links): wire the scan inside `refresh_vault` — the single call site, already carrying the best-effort eprintln pattern (record_okf_scan is the template).
- 22-05 (docs): scheduler behavior is operator-visible via stderr (`auto-refresh: ...` lines) and the two DB columns.