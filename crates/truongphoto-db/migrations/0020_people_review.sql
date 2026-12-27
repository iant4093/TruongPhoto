-- Reversible face review, plus durable recovery for pending embedding writes.
ALTER TABLE faces ADD COLUMN ignored INTEGER NOT NULL DEFAULT 0;
CREATE TABLE people_history (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    label TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    scope TEXT NOT NULL,
    before_json TEXT NOT NULL,
    after_json TEXT NOT NULL
);
CREATE INDEX idx_assets_analysis_pending ON assets(capture_at_ms DESC, id DESC)
    WHERE deleted_at_ms IS NULL AND is_hidden=0 AND ai_stage<2;
CREATE TABLE analysis_status (
    asset_id TEXT PRIMARY KEY REFERENCES assets(id) ON DELETE CASCADE,
    vision INTEGER NOT NULL DEFAULT 0,
    faces INTEGER NOT NULL DEFAULT 0,
    ocr INTEGER NOT NULL DEFAULT 0,
    ocr_model TEXT,
    refresh INTEGER NOT NULL DEFAULT 0
);
-- SQLite commits the vector bytes with the logical mapping. Acknowledgement
-- happens only after the corresponding flat stores are durable. A deletion
-- supersedes an unflushed addition and survives a crash during a rescan.
CREATE TABLE vector_log (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    namespace TEXT NOT NULL,
    slot INTEGER NOT NULL,
    payload BLOB,
    UNIQUE(namespace,slot)
);
CREATE TRIGGER forget_vision_slot AFTER DELETE ON vision_embeddings BEGIN
    INSERT OR REPLACE INTO vector_log(namespace,slot) VALUES(OLD.model_tier,OLD.vector_id);
END;
CREATE TRIGGER forget_face_slot AFTER DELETE ON face_embeddings BEGIN
    INSERT OR REPLACE INTO vector_log(namespace,slot) VALUES('faces',OLD.vector_id);
END;
CREATE INDEX idx_unassigned_faces ON faces(asset_id) WHERE person_id IS NULL AND assigned_by!='manual';

-- Main-file replacement invalidates geometry. Carry user decisions forward
-- only if the new pixels contain the same face at the same position.
CREATE TABLE previous_face_choices (
    asset_id TEXT NOT NULL REFERENCES assets(id) ON DELETE CASCADE,
    person_id TEXT REFERENCES people(id) ON DELETE CASCADE,
    slot INTEGER NOT NULL,
    x REAL NOT NULL, y REAL NOT NULL, w REAL NOT NULL, h REAL NOT NULL,
    ignored INTEGER NOT NULL,
    PRIMARY KEY(asset_id,slot)
);
CREATE INDEX idx_previous_choices_person ON previous_face_choices(person_id);
CREATE TABLE pending_centroids (
    person_id TEXT PRIMARY KEY REFERENCES people(id) ON DELETE CASCADE
);

CREATE TABLE pending_face_groups (
    face_id TEXT PRIMARY KEY REFERENCES faces(id) ON DELETE CASCADE
);

-- Separate from manual dismissals so undoing one automatic round never
-- invalidates the history of an earlier round.
CREATE TABLE people_auto_exclusions (
    person_a TEXT NOT NULL REFERENCES people(id) ON DELETE CASCADE,
    person_b TEXT NOT NULL REFERENCES people(id) ON DELETE CASCADE,
    PRIMARY KEY (person_a, person_b),
    CHECK (person_a < person_b)
);
CREATE INDEX idx_auto_exclusions_b ON people_auto_exclusions(person_b);
