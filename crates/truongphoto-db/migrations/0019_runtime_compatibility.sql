-- Early People preview builds used migration numbers 16 and 17 before
-- adopting the desktop schema. Supply missing queue state on those builds
-- and retain any existing data. On 1.0.234 this is an idempotent check.
CREATE TABLE IF NOT EXISTS ai_skipped_assets (
    asset_id TEXT PRIMARY KEY NOT NULL REFERENCES assets(id) ON DELETE CASCADE,
    skipped_at_ms INTEGER NOT NULL
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS idx_vision_embeddings_asset_id ON vision_embeddings(asset_id);
