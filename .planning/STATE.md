---
gsd_state_version: 1.0
milestone: v1.6
milestone_name: Offline Reading & Polish
status: ready_to_plan
stopped_at: Phase 22 implemented on main and UAT completed on isolated local fixture; Phase 23 work exists locally but is unfinished and unpublished
last_updated: 2026-12-28T00:00:00.000Z
last_activity: 2026-12-28 -- Document 1.6.2, pending work and next steps; see GitHub releases for published binaries
progress:
  total_phases: 5
  completed_phases: 1
  total_plans: 3
  completed_plans: 3
  percent: 20
---

# Project State

## Project Reference

See: .planning/PROJECT.md (updated 2026-10-25)

**Core value:** Load an Obsidian/llm-wiki vault and serve it instantly as a navigable, multi-user, secured mdBook site.
**Current focus:** Phase 23 — offline visited-page cache; see [NEXT-STEPS.md](NEXT-STEPS.md).

## Current Position

Phase: 23
Plan: v7 exists in the separate local worktree, not yet published here; reconcile its partially implemented changes with current main before resuming.
Status: Offline work unfinished and not shipped. Phase 22 code is on main; its local isolated UAT passed (15/15 core checks; historical 686 passed, 4 ignored, optional OKF validators absent), but its formal closure evidence has not yet been reconciled here.
Last activity: 2026-12-28

## Performance Metrics

**Velocity:**

- Total plans completed: n/a (pre-GSD phases used `.planning/phases/*/…-PLAN.md`)
- Historical detail: .planning/STATE-LOG.md

**By Phase:**

| Phase | Plans | Status |
|-------|-------|--------|
| 00–09.1 | pre-GSD | Complete (v0.1.0 → v0.1.20) |
| 10. mcp | 6 | Complete (v1.0.0) |
| 11. polish v1.0 | 5 | Complete (v1.0.0) |
| 12–14. demo lock/changes/upload | — | Complete (v1.1.0) |
| 15–17. ETag/API/OIDC | — | Complete (v1.2) |
| 18. okf-bundle-support | — | Complete (v1.3) |
| 19. statistics-observability | — | Complete (v1.4, 2026-11-18) |
| 20. okf-ecosystem-quick-wins | 6/6 | Complete (2026-11-20) — validators 0/0 + badge + viz.html in export; 611 tests green; review 5 findings fixed; verifier 5/5 |
| 21. ui-polish | 3/3 | Complete (2026-11-22) — interactive OKF badge + Looks picker + Vault Edit realign; 623 tests green; review HIGH fixed (mdbook-theme double-fire); live browser UAT 4/4 (167d1df) |
| 22. vault-ops | 5/5 | Implemented on main; isolated local UAT passed, optional OKF validators skipped |
| 23. offline-visited-cache | — | Partially started in a separate local worktree; not shipped |

## Quick Tasks Completed

| Date | Task | Status |
|------|------|--------|
| 2026-11-20 | README tagline — foreground OKF import/read (`quick/20261120-readme-okf-tagline`) | complete ✓ |
| 2026-11-20 | README — "detected at import" wording (`quick/20261120-readme-detected-at-import`) | complete ✓ |

## Accumulated Context

### Roadmap Evolution

- Phase 10.1 inserted after Phase 10: Home UX: vault actions, share by email, statistics (URGENT)
- 2026-10-28: v1.1.0 milestone opened — Phase 12 (demo lock + per-vault page-numbers toggle + mdBook theme), Phase 13 (wiki-changes log in Statistics), Phase 14 (local vault upload). Driven by user feedback on the live demo (issues #7/#8/#9 + new requests).
- 2026-10-30: v1.2 Team Access roadmap created — Phase 15 (etag-conflict), Phase 16 (rest-api), Phase 17 (oidc-sso). Order per research consensus (`.planning/research/SUMMARY.md`): ETag → REST → OIDC; numbering continues from 14.
- Phase 18.1 inserted after Phase 18: Tech debt cleanup: fmt_date fix + phase-18 LOW test gaps (from v1.3 milestone audit) (URGENT)

### Decisions

Full log in PROJECT.md (Key Decisions) and STATE-LOG.md (AD-1..AD-14, PRD-1..PRD-6). Recent decisions affecting current work:

- [Phase 8b / AD-14]: vault = Obsidian/llm-wiki converted in-pipeline into `.morinet-build/` — MCP (Phase 10) must read the converted source, not the compiled `book/`
- [Phase 8]: groups + personal vaults + quotas — MCP tools only see the vaults accessible to the user (same ACL as WebDAV)
- [Phase 9b]: design system stabilized — do not touch the CSS without an Impeccable pass (skill `ui-design-passes`)
- [Ops]: CI Linux-only; cargo-dist `release.yml` untouchable; mdBook themes are frozen at build → Refresh after asset changes (pitfall #24)

### Pending Todos

- [ ] [Logo-based favicon](todos/pending/2026-12-27-favicon-logo.md).
- [ ] [Impeccable configuration-page pass](todos/pending/2026-12-28-impeccable-configuration.md).

### Blockers/Concerns

- ~~MCP auth undecided~~ → RESOLVED 2026-10-25: dedicated API token (`.planning/phases/10-mcp/CONTEXT.md`)
- `mdbook` CLI required in the prod PATH (LOUD failure if missing) — to document in the README (Phase 11)

## Deferred Items

| Category | Item | Status | Deferred At |
|----------|------|--------|-------------|
| v1 out of scope | Real-time collab, mobile apps, SSO, webhooks, encryption at rest | Carried to post-v1 | v0.1 planning |
| v1.2 human UAT | 15-HUMAN-UAT rclone/Obsidian real WebDAV smoke test | Pending operator | 2026-11-06 milestone close |
| v1.2 human UAT | 17-HUMAN-UAT real-IdP SSO smoke test (Keycloak/Authentik/Authelia) | Pending operator | 2026-11-06 milestone close |
| v1.2 test gaps | G1 SSO→API token→/api/v1 composed test; G2 group-revocation direct test; G3 shared-vault coexistence | Open (v1.3 quick task) | 2026-11-06 milestone audit |
| v1.2 accepted debt | JWKS/discovery uncached (REV-17-02); no Secure cookie attr (pre-existing, D-02); no Cache-Control on API; fixed-window burst; Bearer case-sensitivity | Accepted | 2026-11-06 milestone audit |

## Session Continuity

Last update: 2026-12-28
Stopped at: Phase 23 partially started locally and not shipped; reconcile with main before continuing.
Resume file: .planning/NEXT-STEPS.md

## Useful links

- ROADMAP: `.planning/ROADMAP.md` · Shipped requirements: `.planning/milestones/`
- Handoff: `.planning/HANDOFF.md` · Changelog + AD/PRD + notable errors: `.planning/STATE-LOG.md`
- Pre-GSD phases: `.planning/phases/` · Live: https://morinet.treklair.fr

## Operator Next Steps

- Resume Phase 23 per [NEXT-STEPS.md](NEXT-STEPS.md), preserving the existing local work.

## Deferred Items

Items acknowledged and deferred at v1.3 milestone close 2026-11-06:

| Category | Item | Status |
|----------|------|--------|
| uat | 15-HUMAN-UAT — real rclone/Obsidian WebDAV smoke test | partial (1 scenario open) |
| uat | 17-HUMAN-UAT — real IdP smoke test (Keycloak/Authentik/Authelia) | pending |
