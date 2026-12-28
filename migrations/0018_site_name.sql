-- Migration 0018: add customizable site_name to site_branding
-- Backward compatible: existing rows get the default 'MoriNet'.
ALTER TABLE site_branding
    ADD COLUMN site_name TEXT NOT NULL DEFAULT 'MoriNet'
    CHECK (length(trim(site_name)) BETWEEN 1 AND 80);
