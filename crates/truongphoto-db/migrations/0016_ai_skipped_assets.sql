-- 0016 — Photos and videos the AI worker gave up on after repeated decode failures (corrupt or
-- unsupported files), so they stop counting as "left to analyse" and don't block a Smart Search
-- quality switch. Cleared when the file changes or the library is re-analysed.
CREATE TABLE IF NOT EXISTS ai_skipped_assets (
    asset_id       TEXT PRIMARY KEY NOT NULL REFERENCES assets(id) ON DELETE CASCADE,
    skipped_at_ms  INTEGER NOT NULL
) WITHOUT ROWID;
