-- Migration 0017: site_branding (singleton branding parameters)
-- Rétrocompatible : absence de ligne = valeurs par défaut actuelles.

CREATE TABLE IF NOT EXISTS site_branding (
    id               INTEGER PRIMARY KEY CHECK (id = 1),
    logo_data        BLOB,
    logo_mime        TEXT,
    logo_position    TEXT NOT NULL DEFAULT 'left'
                     CHECK (logo_position IN ('left', 'right')),
    background_color TEXT,
    foreground_color TEXT,
    accent_color     TEXT,
    CHECK (
        (logo_data IS NULL AND logo_mime IS NULL)
        OR (logo_data IS NOT NULL AND logo_mime IS NOT NULL)
    )
);
