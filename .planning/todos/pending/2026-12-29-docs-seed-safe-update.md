---
status: pending
area: docs
issue: 18
---

# Safe embedded documentation updates

## Goal

Deliver the current-features page and the requested OKF 0.3 documentation bundle without overwriting operator content or taking away the last good rendered book during an unsuccessful update. The existing bundle is OKF 0.2; OKF 0.3 scope and compatibility remain to be implemented and verified separately.

## Findings

- `src/docs_seed.rs` force-writes embedded files whenever the existing seed marker is stale or missing. An interrupted boot followed by a retry can overwrite operator changes.
- Existing version-2 installations will not receive a newly embedded page unless an explicit migration or independent detection is added.
- A native build can skip work when `book/index.html` exists; deleting the existing book before a successful rebuild risks losing the last working render.
- WebDAV's existing per-vault lock is process-local and does not protect against external writers or another server. A check followed by rename alone does not prevent lost concurrent edits.

## Safety requirements

- Never silently replace an existing source page, `book.toml`, `SUMMARY.md`, or a pre-existing new-page file. Use atomic no-replace creation for missing files; surface conflicts.
- Prefer preserving a customized summary byte-for-byte and reporting that a navigation link requires manual insertion over attempting an unsafe automatic merge. The exact experience for conflicts must be documented.
- Distinguish known older, current, absent, malformed and unknown/newer markers. Unknown newer versions must not be downgraded or treated as permission to overwrite.
- Stage and validate a rebuild before publishing; preserve the last working render on failure. Respect the source/book path assumptions in `sources.rs` and WebDAV. Write the marker last, atomically, only after successful publication, registration and grants; design retry/recovery for each crash boundary.
- Coordinate in-process writers and builds. Do not promise safety against independent filesystem writers or multiple server processes without an OS-level locking protocol honored by all participants.
- Keep existing operator `book.toml` unchanged; surface stale or broken preprocessor configuration rather than rewriting it silently.

## Acceptance and tests

- Fresh install, actual version-2 upgrade with old summary and missing page, current marker, missing/partial marker, malformed and newer markers; repeated boots are idempotent.
- Custom pages, book configuration, custom summary, unrelated files and pre-existing target page are preserved byte-for-byte. Test empty files, symlinks, permission errors, no-clobber creation races, and clearly reported conflicts.
- Known old summary can be updated only under a defensible concurrency policy; customized or ambiguous summaries remain unchanged and produce an actionable notice. Confirm the new page is genuinely rendered and reachable where supported.
- Inject failures around source creation, mdBook build, publish, store registration, grants and marker update; old render remains available and retries converge without silent loss.
- Exercise concurrent WebDAV edits and builds with barriers, and document limits for external writers. Verify registration and group grants remain correct.
- Validate the resulting documentation with pinned external OKF tools and perform actual mdBook rendering. Implement and verify the OKF 0.3 bundle requirement; do not close issue #18 merely for adding one page.

## Current work

A separate uncommitted experiment adds `current-features.md` to the embedded page list and contains failing tests for preservation. It is not production-ready or part of 1.6.3. In particular, its test requiring automatic edits to a customized summary conflicts with the conservative policy above and must be revised before implementation.
