-- Keep the existing move index. The new key is filled during ordinary
-- ingestion, without reading the entire library when a desktop upgrades.
ALTER TABLE asset_files ADD COLUMN content_blake3 BLOB;
