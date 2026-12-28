-- Optimistic concurrency for the singleton branding form.
-- Existing rows start at revision zero; no branding row remains absent.
-- The ALTER below preserves existing rows: they are backfilled with the
-- DEFAULT 0, which already satisfies the strengthened CHECK.
ALTER TABLE site_branding
    ADD COLUMN revision INTEGER NOT NULL DEFAULT 0
    -- typeof() = 'integer' blocks REAL promotion: i64::MAX + 1 (2^63) does not
    -- fit in a signed 64-bit integer, so it fails this CHECK atomically instead
    -- of being silently stored as REAL.
    CHECK (typeof(revision) = 'integer' AND revision >= 0);

-- Old writers that do not touch revision still increment on INSERT: an insert
-- relying on DEFAULT 0 is bumped to 1. A writer that already supplies a
-- non-zero revision (e.g. the CAS path inserting 1) is left untouched.
CREATE TRIGGER site_branding_revision_on_insert
AFTER INSERT ON site_branding
WHEN NEW.revision = 0
BEGIN
    UPDATE site_branding SET revision = 1 WHERE id = NEW.id;
END;

-- Old writers that do not touch revision still increment on UPDATE
-- (NEW.revision = OLD.revision). The new CAS writer already writes
-- revision = OLD.revision + 1, so NEW.revision <> OLD.revision and it is not
-- double-incremented. No infinite recursion: the trigger's own UPDATE yields
-- NEW.revision = OLD.revision + 1, which fails the WHEN clause on re-entry.
-- At OLD.revision = i64::MAX, OLD.revision + 1 overflows to REAL and the
-- CHECK above rejects it atomically.
CREATE TRIGGER site_branding_revision_on_update
AFTER UPDATE ON site_branding
WHEN NEW.revision = OLD.revision
BEGIN
    UPDATE site_branding SET revision = OLD.revision + 1 WHERE id = NEW.id;
END;
