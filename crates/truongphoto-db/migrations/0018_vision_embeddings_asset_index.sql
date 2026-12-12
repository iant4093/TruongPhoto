-- 0018 — Look up search embeddings by photo alone. Deleting a photo (Empty Trash, removing a
-- folder, files deleted outside the app) looks up its embeddings by asset_id only; the old
-- index started with the model tier, so every such delete read the whole table. The tier +
-- photo lookups keep using the table's UNIQUE (model_tier, asset_id, timestamp_ms) index.
DROP INDEX IF EXISTS idx_vision_embeddings_asset;
CREATE INDEX IF NOT EXISTS idx_vision_embeddings_asset_id ON vision_embeddings(asset_id);
