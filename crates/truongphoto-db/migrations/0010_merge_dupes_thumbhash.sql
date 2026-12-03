-- 0010 — People merge suggestions, duplicate finder, and blurred timeline placeholders.

-- "Not the same person" answers, stored once per pair with person_a < person_b.
CREATE TABLE IF NOT EXISTS person_merge_dismissals (
    person_a      TEXT NOT NULL,
    person_b      TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    PRIMARY KEY (person_a, person_b)
) WITHOUT ROWID;

-- "Not duplicates" answers from the duplicate finder, stored per pair with asset_a < asset_b.
CREATE TABLE IF NOT EXISTS duplicate_dismissals (
    asset_a       TEXT NOT NULL,
    asset_b       TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    PRIMARY KEY (asset_a, asset_b)
) WITHOUT ROWID;

-- ~25-byte ThumbHash of the thumbnail, decoded in the browser as a blurred placeholder.
ALTER TABLE assets ADD COLUMN thumbhash BLOB;
