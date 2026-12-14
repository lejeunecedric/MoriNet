# Phase 22: vault-ops - Context

**Gathered:** 2026-12-14
**Status:** Ready for planning

<domain>
## Phase Boundary

Vaults refresh themselves (per-vault auto-refresh schedule) and tell the owner when links are broken. OPS-01 = auto-refresh (a value box + minutes/hours/days/weeks selector, best-effort, each run logged in the wiki-changes log like a manual Refresh). OPS-02 = a dead-link report after build/refresh (static analysis, non-blocking, in-app). No external network checks and no email notifications this phase.

Requirements: OPS-01 (issue #12), OPS-02 (issue #14). Depends on Phase 13 (vault_changes convention).
</domain>

<decisions>
## Implementation Decisions

### OPS-01 — Per-vault auto-refresh

- **D-01 (user):** Per-vault setting takes precedence over the existing global loop. A new DB-driven scheduler handles vaults that opted in; the existing global `sync_interval_secs` loop (`src/main.rs:242`) **skips** opted-in vaults and keeps serving the rest. No double refresh.
- **D-02 (discretion):** Storage = one new migration `migrations/0015_vault_ops.sql` adding nullable columns to `vaults`: `auto_refresh_secs INTEGER` (NULL/0 = disabled; normalized seconds — the single source of truth for the scheduler), `last_auto_refresh TEXT` (ISO timestamp of the last *successful* auto-run; drives due calculation), `last_auto_refresh_error TEXT` (last failure message, for owner visibility). Enabled ⇔ `auto_refresh_secs > 0`. Follows the `ALTER TABLE vaults ADD COLUMN` pattern (0006/0009/0013); auto-registered by `sqlx::migrate!` (`src/store.rs:117`).
- **D-03 (discretion):** UI on the existing Edit form (`GET/POST /vault/{slug}/edit`, `src/server.rs:2528`/`:2600`): a number input `auto_refresh_value` + a unit select `auto_refresh_unit` (minutes/hours/days/weeks). On submit, normalize value×unit → `auto_refresh_secs`; on render, de-normalize seconds → (value, unit) (largest unit that divides evenly, else minutes). Empty/0 value = disabled. Extend the `EditForm` struct (`src/server.rs:2512`). Auto-refresh only applies to source-backed (git) vaults — the scheduler skips a vault with no refreshable source (logged, never wedged). Whether the controls are gated on source presence is a planner/executor detail.
- **D-04 (discretion):** Scheduler = a single `tokio::spawn` loop mirroring the global loop (`src/main.rs:242`), fixed 60s tick (matches the smallest unit = minutes). Each tick, query enabled+due vaults (`auto_refresh_secs > 0 AND (last_auto_refresh IS NULL OR now >= last_auto_refresh + auto_refresh_secs)`) and refresh each. The global loop's per-tick iteration must check `auto_refresh_secs` and skip vaults where it is > 0.
- **D-05 (discretion):** Refactor: extract the `refresh_my_vault` core (sync + build + seed + `record_vault_changes` + `record_okf_scan`, `src/server.rs:3375`) into a shared `pub async fn refresh_vault(...)` used by both the HTTP handler and the scheduler — this guarantees auto-refresh logs changes "like a manual Refresh" (criterion 1). Auto-refresh logs with actor `""`, forced `false` (same as the git refresh path, migration 0011 D-06).
- **D-06 (discretion):** Error handling (criterion 2): a failing auto-run is caught, `eprintln!`'d, and written to `last_auto_refresh_error`; `last_auto_refresh` is **not** advanced → the vault retries on the next tick. The book keeps serving (never wedged).

### OPS-02 — Dead-link report

- **D-07 (user):** Static analysis only. Reuse the `links.rs` resolver (`VaultIndex::resolve` → `Resolved::Missing`); **no network fetch**, build never blocked. Flag (a) unresolvable internal `[[wikilinks]]` and (b) malformed targets (e.g. `...` ellipsis, spaces, invalid chars) — categorized "missing page" vs "malformed".
- **D-08 (user):** In-app only. The report is a new section on the vault's **Statistics** page (`vault_stats`, `src/server.rs:2910`, alongside "OKF conformance" + "Wiki changes") + a banner where the owner lands after refresh. **No email** this phase.
- **D-09 (discretion):** Detection mirrors `record_okf_scan` (`src/server.rs:3358`): a new `pub async fn record_dead_links_scan(store, slug, vault_dir) -> anyhow::Result<()>`, best-effort, writes JSON only after a complete scan; called at refresh (manual + auto) after build. **No meta-file suppression in v1** — B3Wiki `[[wikilinks]]` literals (log.md/SCHEMA/README) are also flagged; a known false-positive limitation, documented for the owner to judge, not silently filtered.
- **D-10 (discretion):** Report storage mirrors `okf_json` (migration 0013): a `dead_links_json TEXT` column added by `0015_vault_ops.sql`. Serialized `{scanned_at, total, links:[{target, page, kind}]}`. The Statistics page renders from the stored scan (never re-scan at render — Phase 21 pattern).
- **D-11 (discretion):** The banner appears where the owner lands after a refresh (manual refresh redirects to `/vault/{slug}/`), so it is injected into the vault chrome when `dead_links_json` is non-empty (per-request store fetch — the Phase 21 D-03 precedent notes this as a new capability, but it is in scope here because the banner is user-selected). If the per-request fetch proves costly, fall back to a banner atop the Statistics report section. Planner decides the mechanism.

### Claude's Discretion
- D-02…D-06 and D-09…D-11 are Claude-recommended decisions (the user answered the three scope questions and delegated the rest); recorded here so planner/executor do not re-ask.
- Exact malformed-target heuristic, the de-normalize unit-picking rule, and banner/report styling within existing classes are flexible.
- **Carried constraint (Phase 19 D-03):** no new CSS without an Impeccable pass — reuse `field`/`panel`/`table`/`pill` classes; if new CSS is truly needed, flag it for an Impeccable pass rather than adding ad-hoc styles.
</decisions>

<canonical_refs>
## Canonical References

### Requirements (scope source)
- `.planning/REQUIREMENTS.md` — OPS-01 (:20), OPS-02 (:21), traceability (:56-57)
- `.planning/ROADMAP.md` — Phase 22 details (:156-166), 5 success criteria

### GitHub issues
- https://github.com/lejeunecedric/MoriNet/issues/12 — per-vault auto-refresh schedule
- https://github.com/lejeunecedric/MoriNet/issues/14 — dead-link report at Refresh

### Code anchors (current HEAD 167d1df)
- `src/server.rs` — `refresh_my_vault` (:3375, refactor source), `record_vault_changes` (:3327), `record_okf_scan` (:3358, pattern to mirror), `vault_edit_page` (:2528) + `vault_edit_submit` (:2600) + `EditForm` (:2512), `vault_stats` (:2910, report section), `inject_vault_chrome` (:849, banner)
- `src/main.rs` — global sync loop (:242, `sync_interval_secs`, must skip opted-in vaults)
- `src/obsidian/links.rs` — `VaultIndex`, `resolve`, `Resolved::Missing` (static link resolution to reuse)
- `src/store.rs` — accessor pattern `set_vault_okf` (:976), `keep_page_numbers` (:1344), `theme` (:1364); `sqlx::migrate!` (:117)
- `migrations/0013_okf_conformance.sql` — `okf_json` JSON-blob column pattern (mirrored by `dead_links_json`)
- `migrations/0010_vault_changes.sql` / `0011_vault_changes_forced_actor.sql` — wiki-changes log schema + actor semantics

### Prior-phase constraints
- Phase 19 D-03 — **no new CSS without an Impeccable pass**; reuse existing classes
- Phase 13 — vault_changes convention (auto-refresh must log changes the same way)
</canonical_refs>

<code_context>
## Existing Code Insights

### Reusable Assets
- `links.rs::VaultIndex::resolve` — returns `Resolved::Missing` for unresolvable `[[wikilinks]]`; the static core of the dead-link scan (no network).
- `record_okf_scan` (`src/server.rs:3358`) — best-effort scan → `set_vault_okf` JSON; the exact template for `record_dead_links_scan`.
- `refresh_my_vault` core (:3375) — sync + build + seed + record_vault_changes + record_okf_scan; extract into a shared `refresh_vault` for handler + scheduler.
- `vault_stats` panels (:2910, "OKF conformance" :3016, "Wiki changes" :3182) — the report section slots in beside them.
- `EditForm` + existing `field`/`panel` classes — the auto-refresh controls extend the existing Edit form.

### Established Patterns
- Migrations are `ALTER TABLE vaults ADD COLUMN`, auto-registered by `sqlx::migrate!` (`src/store.rs:117`).
- Scan artifacts are JSON-blob columns (`okf_json`), written once after a complete scan, rendered from storage (never re-scan at render).
- HTML built inline via `format!` + `html_escape`; no template engine.
- Best-effort background work: `anyhow::Result` up to the caller's `eprintln!` arm; never wedge the main path.

### Integration Points
- Global loop `src/main.rs:242` — add a skip for vaults with `auto_refresh_secs > 0`.
- Refresh paths (manual `refresh_my_vault` + auto scheduler) — call `record_dead_links_scan` after build.
- `vault_stats` — render the `dead_links_json` report.
- `inject_vault_chrome` — banner when the report is non-empty.
</code_context>

<specifics>
## Specific Ideas

- B3Wiki anchor: `data/repos/b3wiki/log.md:131` contains `[[comparisons/...|alias]]` — a malformed wikilink (the `...` ellipsis) the static scan must catch (criterion 3). Note: the same file also carries `[[wikilinks]]` meta-literals (lines 96-97) that will be flagged too (D-09 limitation).
- "Notify the owner" is satisfied in-app (Statistics section + banner); email is explicitly out of scope this phase.
</specifics>

<deferred>
## Deferred Ideas

- Live external-URL liveness checking (HEAD/GET 404) — user declined (static only); would be its own phase.
- Email notification of dead links — user declined (in-app only); the SMTP plumbing exists (`src/email.rs`) if ever needed.
- Meta-file false-positive suppression (`[[wikilinks]]` literals in log.md/SCHEMA/README) — a refinement candidate if the report proves noisy in UAT.
</deferred>

---

*Phase: 22-vault-ops*
*Context gathered: 2026-12-14*