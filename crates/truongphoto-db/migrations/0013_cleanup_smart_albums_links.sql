-- 0013 — Blurry-photo cleanup answers, smart albums (saved searches), and share-link options.

-- Photos the user chose to keep from the "possibly blurry" list.
CREATE TABLE IF NOT EXISTS blurry_dismissals (
    asset_id       TEXT PRIMARY KEY NOT NULL REFERENCES assets(id) ON DELETE CASCADE,
    created_at_ms  INTEGER NOT NULL
) WITHOUT ROWID;

-- Saved searches shown as albums that fill themselves (request_json is a SearchRequest).
CREATE TABLE IF NOT EXISTS smart_albums (
    id             TEXT PRIMARY KEY NOT NULL,
    owner_user_id  TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    title          TEXT NOT NULL,
    request_json   TEXT NOT NULL,
    created_at_ms  INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_smart_albums_owner ON smart_albums(owner_user_id);

-- Share links: optional expiry and whether guests may download originals.
ALTER TABLE album_public_links ADD COLUMN expires_at_ms INTEGER;
ALTER TABLE album_public_links ADD COLUMN allow_download INTEGER NOT NULL DEFAULT 0;
