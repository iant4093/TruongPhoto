-- 0015 — Marks a trashed photo whose files are being moved out right now, so a Restore at the
-- same moment can't "succeed" for a photo whose files are already gone.
ALTER TABLE assets ADD COLUMN purge_claim INTEGER NOT NULL DEFAULT 0;
