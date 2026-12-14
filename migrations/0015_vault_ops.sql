-- Phase 22 (OPS-01 auto-refresh, OPS-02 dead-links report; D-02, D-10):
-- per-vault vault-ops state. Additive-only, nullable ALTER TABLE ADD COLUMN
-- (0013 precedent) — a rolled-back binary ignores the new columns (T-22-01).
--
--   auto_refresh_secs       normalized refresh interval in seconds; the single
--                           source of truth for the scheduler. NULL or 0 =
--                           disabled (enabled <=> secs > 0, D-02).
--   last_auto_refresh       datetime('now')-format UTC timestamp of the last
--                           *successful* auto-run; written ONLY by
--                           mark_auto_refresh_ok (server clock, D-02/D-06).
--   last_auto_refresh_error last failure message (clipped to 500 chars at a
--                           char boundary), for owner visibility; success
--                           clears it (D-06).
--   dead_links_json         serialized dead-links report {scanned_at, total,
--                           links:[...]}; opaque TEXT to the store — serde
--                           validates in Rust at read sites, never in SQL
--                           (mirrors okf_json, D-10). NULL = never scanned.

ALTER TABLE vaults ADD COLUMN auto_refresh_secs INTEGER;
ALTER TABLE vaults ADD COLUMN last_auto_refresh TEXT;
ALTER TABLE vaults ADD COLUMN last_auto_refresh_error TEXT;
ALTER TABLE vaults ADD COLUMN dead_links_json TEXT;