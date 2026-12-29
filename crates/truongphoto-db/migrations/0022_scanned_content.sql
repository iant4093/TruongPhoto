-- Keep the existing move index. The new key is filled during ordinary
-- ingestion, without reading the entire library when a desktop upgrades.
ALTER TABLE asset_files ADD COLUMN content_blake3 BLOB;
-- A targeted write can preserve both size and timestamp. An older file
-- without a full key must not be approved for disposal just because its
-- metadata matches. A successful refresh after restore clears this flag.
ALTER TABLE asset_files ADD COLUMN rescan_required INTEGER NOT NULL DEFAULT 0;
