-- 0014 — Saved stack covers: which visible version represents each stack on the timeline.
-- Kept exactly in step by triggers on every column that decides the cover (same order as the
-- timeline's stack-collapse rule), so the full-library timeline no longer recomputes it per row.

CREATE TABLE IF NOT EXISTS stack_covers (
    stack_group_id TEXT PRIMARY KEY NOT NULL,
    asset_id       TEXT NOT NULL
) WITHOUT ROWID;

DELETE FROM stack_covers;
INSERT INTO stack_covers (stack_group_id, asset_id)
SELECT stack_group_id, id FROM (
    SELECT a.stack_group_id, a.id,
           ROW_NUMBER() OVER (
               PARTITION BY a.stack_group_id
               ORDER BY a.stack_rank DESC,
                        COALESCE(p.exif_modified_at_ms, af.mtime_ms, a.capture_at_ms) DESC,
                        a.id DESC
           ) AS rn
    FROM assets a
    LEFT JOIN deterministic_photo_meta p ON p.asset_id = a.id
    LEFT JOIN asset_files af ON af.id = a.primary_file_id
    WHERE a.stack_group_id IS NOT NULL AND a.deleted_at_ms IS NULL AND a.is_hidden = 0
) WHERE rn = 1;

CREATE TRIGGER IF NOT EXISTS trg_stack_covers_asset_insert
AFTER INSERT ON assets WHEN NEW.stack_group_id IS NOT NULL
BEGIN
    DELETE FROM stack_covers WHERE stack_group_id = NEW.stack_group_id;
    INSERT INTO stack_covers (stack_group_id, asset_id)
        SELECT a.stack_group_id, a.id
        FROM assets a
        LEFT JOIN deterministic_photo_meta p ON p.asset_id = a.id
        LEFT JOIN asset_files af ON af.id = a.primary_file_id
        WHERE a.stack_group_id = NEW.stack_group_id AND a.deleted_at_ms IS NULL AND a.is_hidden = 0
        ORDER BY a.stack_rank DESC,
                 COALESCE(p.exif_modified_at_ms, af.mtime_ms, a.capture_at_ms) DESC,
                 a.id DESC
        LIMIT 1;
END;

CREATE TRIGGER IF NOT EXISTS trg_stack_covers_asset_update_old
AFTER UPDATE OF stack_group_id, stack_rank, deleted_at_ms, is_hidden, primary_file_id, capture_at_ms
ON assets WHEN OLD.stack_group_id IS NOT NULL
BEGIN
    DELETE FROM stack_covers WHERE stack_group_id = OLD.stack_group_id;
    INSERT INTO stack_covers (stack_group_id, asset_id)
        SELECT a.stack_group_id, a.id
        FROM assets a
        LEFT JOIN deterministic_photo_meta p ON p.asset_id = a.id
        LEFT JOIN asset_files af ON af.id = a.primary_file_id
        WHERE a.stack_group_id = OLD.stack_group_id AND a.deleted_at_ms IS NULL AND a.is_hidden = 0
        ORDER BY a.stack_rank DESC,
                 COALESCE(p.exif_modified_at_ms, af.mtime_ms, a.capture_at_ms) DESC,
                 a.id DESC
        LIMIT 1;
END;

CREATE TRIGGER IF NOT EXISTS trg_stack_covers_asset_update_new
AFTER UPDATE OF stack_group_id, stack_rank, deleted_at_ms, is_hidden, primary_file_id, capture_at_ms
ON assets WHEN NEW.stack_group_id IS NOT NULL AND NEW.stack_group_id IS NOT OLD.stack_group_id
BEGIN
    DELETE FROM stack_covers WHERE stack_group_id = NEW.stack_group_id;
    INSERT INTO stack_covers (stack_group_id, asset_id)
        SELECT a.stack_group_id, a.id
        FROM assets a
        LEFT JOIN deterministic_photo_meta p ON p.asset_id = a.id
        LEFT JOIN asset_files af ON af.id = a.primary_file_id
        WHERE a.stack_group_id = NEW.stack_group_id AND a.deleted_at_ms IS NULL AND a.is_hidden = 0
        ORDER BY a.stack_rank DESC,
                 COALESCE(p.exif_modified_at_ms, af.mtime_ms, a.capture_at_ms) DESC,
                 a.id DESC
        LIMIT 1;
END;

CREATE TRIGGER IF NOT EXISTS trg_stack_covers_asset_delete
AFTER DELETE ON assets WHEN OLD.stack_group_id IS NOT NULL
BEGIN
    DELETE FROM stack_covers WHERE stack_group_id = OLD.stack_group_id;
    INSERT INTO stack_covers (stack_group_id, asset_id)
        SELECT a.stack_group_id, a.id
        FROM assets a
        LEFT JOIN deterministic_photo_meta p ON p.asset_id = a.id
        LEFT JOIN asset_files af ON af.id = a.primary_file_id
        WHERE a.stack_group_id = OLD.stack_group_id AND a.deleted_at_ms IS NULL AND a.is_hidden = 0
        ORDER BY a.stack_rank DESC,
                 COALESCE(p.exif_modified_at_ms, af.mtime_ms, a.capture_at_ms) DESC,
                 a.id DESC
        LIMIT 1;
END;

CREATE TRIGGER IF NOT EXISTS trg_stack_covers_meta_insert
AFTER INSERT ON deterministic_photo_meta WHEN (SELECT stack_group_id FROM assets WHERE id = NEW.asset_id) IS NOT NULL
BEGIN
    DELETE FROM stack_covers WHERE stack_group_id = (SELECT stack_group_id FROM assets WHERE id = NEW.asset_id);
    INSERT INTO stack_covers (stack_group_id, asset_id)
        SELECT a.stack_group_id, a.id
        FROM assets a
        LEFT JOIN deterministic_photo_meta p ON p.asset_id = a.id
        LEFT JOIN asset_files af ON af.id = a.primary_file_id
        WHERE a.stack_group_id = (SELECT stack_group_id FROM assets WHERE id = NEW.asset_id) AND a.deleted_at_ms IS NULL AND a.is_hidden = 0
        ORDER BY a.stack_rank DESC,
                 COALESCE(p.exif_modified_at_ms, af.mtime_ms, a.capture_at_ms) DESC,
                 a.id DESC
        LIMIT 1;
END;

CREATE TRIGGER IF NOT EXISTS trg_stack_covers_meta_update
AFTER UPDATE OF exif_modified_at_ms ON deterministic_photo_meta
WHEN (SELECT stack_group_id FROM assets WHERE id = NEW.asset_id) IS NOT NULL
BEGIN
    DELETE FROM stack_covers WHERE stack_group_id = (SELECT stack_group_id FROM assets WHERE id = NEW.asset_id);
    INSERT INTO stack_covers (stack_group_id, asset_id)
        SELECT a.stack_group_id, a.id
        FROM assets a
        LEFT JOIN deterministic_photo_meta p ON p.asset_id = a.id
        LEFT JOIN asset_files af ON af.id = a.primary_file_id
        WHERE a.stack_group_id = (SELECT stack_group_id FROM assets WHERE id = NEW.asset_id) AND a.deleted_at_ms IS NULL AND a.is_hidden = 0
        ORDER BY a.stack_rank DESC,
                 COALESCE(p.exif_modified_at_ms, af.mtime_ms, a.capture_at_ms) DESC,
                 a.id DESC
        LIMIT 1;
END;

CREATE TRIGGER IF NOT EXISTS trg_stack_covers_meta_delete
AFTER DELETE ON deterministic_photo_meta WHEN (SELECT stack_group_id FROM assets WHERE id = OLD.asset_id) IS NOT NULL
BEGIN
    DELETE FROM stack_covers WHERE stack_group_id = (SELECT stack_group_id FROM assets WHERE id = OLD.asset_id);
    INSERT INTO stack_covers (stack_group_id, asset_id)
        SELECT a.stack_group_id, a.id
        FROM assets a
        LEFT JOIN deterministic_photo_meta p ON p.asset_id = a.id
        LEFT JOIN asset_files af ON af.id = a.primary_file_id
        WHERE a.stack_group_id = (SELECT stack_group_id FROM assets WHERE id = OLD.asset_id) AND a.deleted_at_ms IS NULL AND a.is_hidden = 0
        ORDER BY a.stack_rank DESC,
                 COALESCE(p.exif_modified_at_ms, af.mtime_ms, a.capture_at_ms) DESC,
                 a.id DESC
        LIMIT 1;
END;

CREATE TRIGGER IF NOT EXISTS trg_stack_covers_file_insert
AFTER INSERT ON asset_files WHEN (SELECT stack_group_id FROM assets WHERE id = NEW.asset_id) IS NOT NULL
BEGIN
    DELETE FROM stack_covers WHERE stack_group_id = (SELECT stack_group_id FROM assets WHERE id = NEW.asset_id);
    INSERT INTO stack_covers (stack_group_id, asset_id)
        SELECT a.stack_group_id, a.id
        FROM assets a
        LEFT JOIN deterministic_photo_meta p ON p.asset_id = a.id
        LEFT JOIN asset_files af ON af.id = a.primary_file_id
        WHERE a.stack_group_id = (SELECT stack_group_id FROM assets WHERE id = NEW.asset_id) AND a.deleted_at_ms IS NULL AND a.is_hidden = 0
        ORDER BY a.stack_rank DESC,
                 COALESCE(p.exif_modified_at_ms, af.mtime_ms, a.capture_at_ms) DESC,
                 a.id DESC
        LIMIT 1;
END;

CREATE TRIGGER IF NOT EXISTS trg_stack_covers_file_update
AFTER UPDATE OF mtime_ms, asset_id ON asset_files
WHEN (SELECT stack_group_id FROM assets WHERE id = NEW.asset_id) IS NOT NULL
BEGIN
    DELETE FROM stack_covers WHERE stack_group_id = (SELECT stack_group_id FROM assets WHERE id = NEW.asset_id);
    INSERT INTO stack_covers (stack_group_id, asset_id)
        SELECT a.stack_group_id, a.id
        FROM assets a
        LEFT JOIN deterministic_photo_meta p ON p.asset_id = a.id
        LEFT JOIN asset_files af ON af.id = a.primary_file_id
        WHERE a.stack_group_id = (SELECT stack_group_id FROM assets WHERE id = NEW.asset_id) AND a.deleted_at_ms IS NULL AND a.is_hidden = 0
        ORDER BY a.stack_rank DESC,
                 COALESCE(p.exif_modified_at_ms, af.mtime_ms, a.capture_at_ms) DESC,
                 a.id DESC
        LIMIT 1;
END;

CREATE TRIGGER IF NOT EXISTS trg_stack_covers_file_update_old
AFTER UPDATE OF asset_id ON asset_files
WHEN NEW.asset_id IS NOT OLD.asset_id AND (SELECT stack_group_id FROM assets WHERE id = OLD.asset_id) IS NOT NULL
BEGIN
    DELETE FROM stack_covers WHERE stack_group_id = (SELECT stack_group_id FROM assets WHERE id = OLD.asset_id);
    INSERT INTO stack_covers (stack_group_id, asset_id)
        SELECT a.stack_group_id, a.id
        FROM assets a
        LEFT JOIN deterministic_photo_meta p ON p.asset_id = a.id
        LEFT JOIN asset_files af ON af.id = a.primary_file_id
        WHERE a.stack_group_id = (SELECT stack_group_id FROM assets WHERE id = OLD.asset_id) AND a.deleted_at_ms IS NULL AND a.is_hidden = 0
        ORDER BY a.stack_rank DESC,
                 COALESCE(p.exif_modified_at_ms, af.mtime_ms, a.capture_at_ms) DESC,
                 a.id DESC
        LIMIT 1;
END;

CREATE TRIGGER IF NOT EXISTS trg_stack_covers_file_delete
AFTER DELETE ON asset_files WHEN (SELECT stack_group_id FROM assets WHERE id = OLD.asset_id) IS NOT NULL
BEGIN
    DELETE FROM stack_covers WHERE stack_group_id = (SELECT stack_group_id FROM assets WHERE id = OLD.asset_id);
    INSERT INTO stack_covers (stack_group_id, asset_id)
        SELECT a.stack_group_id, a.id
        FROM assets a
        LEFT JOIN deterministic_photo_meta p ON p.asset_id = a.id
        LEFT JOIN asset_files af ON af.id = a.primary_file_id
        WHERE a.stack_group_id = (SELECT stack_group_id FROM assets WHERE id = OLD.asset_id) AND a.deleted_at_ms IS NULL AND a.is_hidden = 0
        ORDER BY a.stack_rank DESC,
                 COALESCE(p.exif_modified_at_ms, af.mtime_ms, a.capture_at_ms) DESC,
                 a.id DESC
        LIMIT 1;
END;
