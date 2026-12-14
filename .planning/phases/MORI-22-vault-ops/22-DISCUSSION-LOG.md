# Phase 22: vault-ops - Discussion Log

> **Audit trail only.** Do not use as input to planning, research, or execution agents.
> Decisions are captured in CONTEXT.md — this log preserves the alternatives considered.

**Date:** 2026-12-14
**Phase:** 22-vault-ops
**Areas discussed:** OPS-02 detection scope, OPS-01 scheduler coexistence, report surface/notification. Storage, UI, refactor, and error handling left to Claude's discretion.

---

## OPS-02 — Dead-link detection scope (D-07)

### Question — What should the report detect?

| Option | Description | Selected |
|--------|-------------|----------|
| Static analysis only (Recommended) | Malformed targets + unresolvable internal [[wikilinks]]; reuse links.rs; no network; build never blocked | ✓ |
| Static + live external checks | Also HEAD/GET external [text](url) for 404s; adds a network layer, timeouts, 403/rate-limit risk | |

**User's choice:** Static analysis only.
**Notes:** The B3Wiki anchor ([[comparisons/...|alias]], log.md:131) is a statically detectable malformed wikilink; "missing pages" = internal links that do not resolve. Live checks would be slower, riskier, and could violate "never a build failure".

## OPS-01 — Scheduler coexistence (D-01)

### Question — How does per-vault auto-refresh coexist with the global sync_interval_secs loop?

| Option | Description | Selected |
|--------|-------------|----------|
| Per-vault takes precedence (Recommended) | New DB-driven scheduler handles opted-in vaults (logs changes like a manual Refresh); the global loop skips them and keeps serving the rest | ✓ |
| Replace the global loop | Per-vault setting is the only background refresh; non-opted-in vaults never auto-refresh | |
| Keep both independent | A vault could be refreshed by both loops (double-refresh risk) | |

**User's choice:** Per-vault takes precedence.

## Report surface + notification (D-08)

### Question — Where does the report appear, and does "notify the owner" include email?

| Option | Description | Selected |
|--------|-------------|----------|
| In-app only (Recommended) | Statistics page report section + a banner where the owner lands after refresh; no email this phase | ✓ |
| In-app + email | Also email the owner via the existing SMTP plumbing when the report is non-empty | |

**User's choice:** In-app only.

---

## Claude's Discretion

- **Storage (D-02):** migration `0015_vault_ops.sql` — `auto_refresh_secs` (normalized, NULL = disabled), `last_auto_refresh`, `last_auto_refresh_error`; plus `dead_links_json` (D-10, mirroring `okf_json`).
- **UI (D-03):** number input + unit select on the existing Edit form; normalize value×unit → secs; auto-refresh only meaningful for source-backed (git) vaults.
- **Scheduler (D-04):** single tokio loop, 60s tick, due-date query; global loop skips opted-in vaults.
- **Refactor (D-05):** shared `pub async fn refresh_vault` for handler + scheduler.
- **Error handling (D-06):** catch, eprintln, write `last_auto_refresh_error`, do not advance `last_auto_refresh` → retry next tick.
- **Detection (D-09):** mirror `record_okf_scan`; no meta-file suppression in v1 (documented false-positive limitation).
- **Banner (D-11):** vault-chrome banner when the report is non-empty, linking to the Statistics report section; stats-page fallback if the per-request fetch is costly.

## Deferred Ideas

- Live external-URL liveness checks (user declined — static only).
- Email notification of dead links (user declined — in-app only).
- Meta-file false-positive suppression (refinement candidate if noisy in UAT).