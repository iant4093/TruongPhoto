-- Per-face clustering quality (0..1) from head pose, face size and detection confidence.
-- NULL for faces detected before this migration.
ALTER TABLE faces ADD COLUMN quality REAL;
