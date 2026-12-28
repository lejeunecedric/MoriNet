-- Migration 0019: add site_language to site_branding
-- Backward compatible: existing rows get the default 'en' (current interface language).
-- Absence of a singleton row still means 'en'.
ALTER TABLE site_branding
    ADD COLUMN site_language TEXT NOT NULL DEFAULT 'en'
    CHECK (site_language IN ('fr', 'en', 'es', 'de'));
