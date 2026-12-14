---
plan: "22-03"
phase: 22
name: auto-refresh-edit-controls
status: complete
completed: "2026-12-14"
requirements-completed: [OPS-01]
tech-tracking:
  rust: "1.5.0 (unchanged — no new Cargo deps, T-22-16)"
  tests: "654 passed / 0 failed / 4 ignored (baseline 640 + 14 new)"
key-files:
  - "src/server.rs — normalize_auto_refresh / denormalize_auto_refresh pure helpers + EditForm fields + render gate/prefill/status line + submit validation/persistence + 14 tests"
key-decisions:
  - "D-03 gate: controls (and the status line, which lives inside the same field div) render ONLY when the fetched source is non-empty; a source-less vault's submit carries the serde-default \"\" fields → Ok(None) → NULL — a harmless no-op, matching the 22-02 scheduler skip exactly"
  - "Reject-never-coerce placement: normalize runs immediately AFTER the THEMES whitelist check and BEFORE any setter, so an Err persists NOTHING — not even the rename (locked by the rejects_bad_unit test asserting the stored name survives too)"
  - "Submit setter is unconditional (plan-specified): Some(secs) enables, None disables (NULL). Safe because the source can never be wiped through the form (empty URL = keep source), so a source-less vault with a live schedule is unreachable via the UI"
  - "Render de-normalizes with the plan's exact formula: largest unit dividing evenly (weeks → days → hours → minutes), else the minutes fallback (secs/60).max(1); NULL/0/negative render as empty value box + minutes selected; stored value never rewritten until submit"
  - "Status line: \"Last auto-refresh: {ts|never}\" + \" — last error: {msg}\" suffix (em-dash U+2014 per plan line 163); timestamp and error both through html_escape (T-22-12); all three store reads best-effort (.ok().flatten()) so a store hiccup degrades to 'never', never breaks the form"
patterns-established:
  - "The edit form's {tf}{ar} template slot: new full-width field blocks append after the theme field, before Save — the UI-03 position lock tolerates insertions between theme and Save"
  - "Escaping tests assert the PAYLOAD (`&lt;script&gt;` present, `<script>alert` absent), never the absence of every `<script>` — the nav shell legitimately ships MENU_JS"
---

# Phase 22 / Plan 22-03 Summary — auto-refresh Edit controls (wave 3)

## Performance

- Full suite: **654 passed / 0 failed / 4 ignored** in ~25s (baseline 640 + 14 new tests).
- `cargo test --lib auto_refresh`: 18 passed / 0 failed (11 new + 7 pre-existing from 22-01/22-02, unmodified).
- `cargo test --lib edit_page`: 11 passed / 0 failed (6 new + 5 pre-existing incl. the UI-03 position lock, UNMODIFIED).
- `cargo test --lib edit_submit`: 9 passed / 0 failed (3 new + 6 pre-existing, unmodified).
- `cargo clippy --all-targets -- -D warnings`: clean. `cargo fmt`: applied, `--check` clean.
- `cargo build --release`: succeeded (~58s). `git diff --stat -- '*.css'`: EMPTY (T-22-15).

## Accomplishments

1. **Task 1 — pure helpers + EditForm + submit wiring (D-03):** `fn normalize_auto_refresh(value, unit) -> Result<Option<i64>, String>` (trim → empty/0 = `Ok(None)`; i64 parse → "auto-refresh value must be a whole number"; negative → "auto-refresh value must not be negative"; unit whitelist minutes=60/hours=3600/days=86400/weeks=604800 → "unknown auto-refresh unit"; `checked_mul` → "auto-refresh value too large"). `fn denormalize_auto_refresh(secs) -> (String, String)` (largest even divisor weeks→days→hours→minutes, else `(secs/60).max(1)` minutes). `EditForm` gained `#[serde(default)] auto_refresh_value` + `#[serde(default)] auto_refresh_unit`. `vault_edit_submit` normalizes right after the THEMES check (Err → `error_page`, nothing persisted) and persists via `set_auto_refresh_secs(&slug, ar_secs)` with the other setters before `Redirect("/")`.
2. **Task 2 — render + owner status line (D-02/D-03):** `vault_edit_page` fetches `auto_refresh_secs` / `last_auto_refresh` / `last_auto_refresh_error` best-effort and renders ONE `<div class="field field-wide">` (zero new CSS — reuses the :2581 convention) with label "Auto-refresh `<small>(empty or 0 = off)</small>`", `<input id="ev-ar-value" type="number" name="auto_refresh_value" min="0" step="1">` prefilled from the denormalized value, `<select id="ev-ar-unit" name="auto_refresh_unit">` with the four options (`selected` on the denormalized unit; NULL/0 → empty box + minutes), and a `<p><small>` status line inside the same div: "Last auto-refresh: {ts|never}" + " — last error: {html_escape(msg)}" when an error is stored. Gated on non-empty source; inserted `{tf}{ar}` between the theme field and Save so the UI-03 inequalities all still hold.
3. **TDD:** RED run first — 12 of the 14 new tests failed against deliberately-wrong stubs (the other 2 — the source-less gate test and the empty/zero test — pass under any sane stub); after the real implementation all 14 pass.

## Task Commits

Not committed by the executor (orchestrator commits after independent verification). Working tree: `src/server.rs` modified (+525/−1), nothing staged.

## Files Created/Modified

- Modified: `src/server.rs` (helpers before `EditForm` ~:2509, EditForm fields, submit validation ~:2674 + setter ~:2711, render block ~:2632 + `{tf}{ar}` template slot, 14 tests ~:5134-5525)
- Created: this summary

## Decisions Made

- **Status line gated with the controls** (inside the same field div): a source-less vault can never auto-refresh (22-02 scheduler skips it), so "Last auto-refresh: never" would be noise there. `edit_page_status_line_never` therefore seeds a SOURCE-BACKED fresh vault.
- **`edit_submit_auto_refresh_empty_disables` pre-sets `Some(1800)`** before the empty POST — a fresh fixture is already NULL, so the un-pre-set version would pass vacuously; the pre-set version locks the actual disable transition.
- **`edit_submit_auto_refresh_rejects_bad_unit` also asserts the vault name survives** ("Renamed" in the POST, "My Book" still stored) — locks "nothing persisted on Err" beyond the schedule, proving validation runs before the rename.
- **Additive test `edit_page_status_line_shows_timestamp`** (not in the plan's named list): locks the `Some(ts)` status arm via `mark_auto_refresh_ok` — without it the timestamp branch would have zero coverage. Same additive-test precedent as 22-01/22-02.
- **Status element is `<p><small>` inside the field div** — the plan offers "inside the same field div or as an adjacent `<p><small>`"; inside keeps the whole gated block one string and visually groups the status with the controls.

## Deviations from Plan

- **Overflow test value corrected (arithmetic):** the plan's example `("999999999999","weeks")` = 6.05e17 does NOT overflow i64 (max 9.22e18) — it would return `Ok`. The test uses `("16000000000000","weeks")` = 9.68e18 > i64::MAX, which genuinely trips `checked_mul`. The plan's INTENT (overflow → Err "auto-refresh value too large", T-22-13) is preserved exactly.
- **Round-trip property stated as the true invariant:** the plan's literal claim `denormalize(normalize(v, unit)) == (v, unit)` for v in 1..=50 fails for 9 of 200 combinations (24h/48h → days; 7d/14d/…/49d → weeks) — a direct consequence of the plan's own D-03 "largest unit that divides evenly" rule. `auto_refresh_roundtrip_property` encodes the mathematically correct property instead: (a) seconds preservation — the rendered pair always re-normalizes to the SAME seconds for every (v, unit); (b) exact pair equality wherever the submitted unit IS canonical (minutes 1..=50, hours 1..=23, days 1..=6, weeks 1..=50).
- **Escaping test scoped to the payload:** the plan says "never raw `<script>`", but the nav shell legitimately ships MENU_JS's `<script>` tag on every page. The test asserts `&lt;script&gt;alert(1)&lt;/script&gt;` present AND `<script>alert` absent — the repo's established pattern (`stats_wiki_changes_escapes_paths`).
- **Baseline note:** the plan text says "baseline 626"; the orchestrator-verified wave-2 baseline is 640. 640 + 14 new = 654. ✓
- All plan-named tests exist and pass; all pre-existing edit/UI-03/theme tests pass UNMODIFIED; zero CSS files touched; zero new routes; zero new Cargo deps.

## Issues Encountered

- Patch-tool Rust linter emits bogus `E0670` ("async fn not permitted in Rust 2015") on every edit — known false positive; `cargo clippy --all-targets -- -D warnings` is the verdict and is clean.
- One real compile error during GREEN: `checked_mul` returns `Result<i64, _>` but the helper returns `Result<Option<i64>, String>` — fixed with `.map(Some)` before `.ok_or_else`.

## User Setup Required

None (user_setup: []). Manual UAT is post-phase (human, per the plan's verification list): open Edit on a git-backed vault → controls visible; set 1 minute → Save → the 22-02 scheduler picks it up within ~60s; open Edit on an uploaded vault → no controls.

## Next Phase Readiness

- 22-04 (dead links): the Edit form and scheduler are untouched by that plan's concerns; `refresh_vault` remains the single wiring point.
- 22-05 (docs): the owner-facing strings to document are the four normalize error messages, the "Auto-refresh (empty or 0 = off)" label, and the "Last auto-refresh: … — last error: …" status line.
- The W3 legacy-vault limitation recorded in 22-02 (scheduler uses `vault_source` only, no git_remote_url fallback) now has a UI edge: a legacy vault with source_url NULL sees NO controls even though a manual Refresh would work. Narrow impact; mirror the fallback in the gate if ever needed.