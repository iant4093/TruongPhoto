-- 0012 — Read-only album links for people on the same network (no account needed).
-- One link per album; deleting the row (or the album) stops the link working.
CREATE TABLE IF NOT EXISTS album_public_links (
    token          TEXT PRIMARY KEY NOT NULL,
    album_id       TEXT NOT NULL UNIQUE REFERENCES albums(id) ON DELETE CASCADE,
    created_by     TEXT REFERENCES users(id) ON DELETE SET NULL,
    created_at_ms  INTEGER NOT NULL
);
