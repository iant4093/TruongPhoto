-- The migration also repairs legacy pairs spanning separate watched
-- folders inside the same transaction. Only those files that need their
-- own preview or an interrupted restore are reopened after startup.
CREATE INDEX IF NOT EXISTS idx_pending_file_refresh
    ON asset_files(folder_id, rel_path) WHERE rescan_required=1 AND is_missing=0;
