-- File-derived caches need to follow replacements even when an older
-- decoder completes later. Existing untouched assets keep their cache keys.
ALTER TABLE assets ADD COLUMN media_revision INTEGER NOT NULL DEFAULT 0;

-- Small, per-folder chat context. Exactly one visible asset contributes
-- to a bucket. Thumbnail and indexing writes never touch this table.
CREATE TABLE chat_facets(
    folder_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    camera TEXT NOT NULL,
    lens TEXT NOT NULL,
    items INTEGER NOT NULL,
    favorites INTEGER NOT NULL,
    PRIMARY KEY(folder_id,kind,camera,lens)
) WITHOUT ROWID;

CREATE VIEW chat_asset_facets AS
SELECT a.id,a.folder_id,a.kind,trim(coalesce(m.camera_model,'')) AS camera,
       trim(coalesce(m.lens_model,'')) AS lens,a.is_favorite AS favorite
FROM assets a LEFT JOIN deterministic_photo_meta m ON m.asset_id=a.id
WHERE a.deleted_at_ms IS NULL AND a.is_hidden=0;

INSERT INTO chat_facets SELECT folder_id,kind,camera,lens,count(*),sum(favorite)
FROM chat_asset_facets GROUP BY folder_id,kind,camera,lens;

-- Reuse the definition of visibility above. Parent deletes remove their
-- contribution before SQLite cascades to the metadata row.
CREATE TRIGGER chat_asset_add AFTER INSERT ON assets BEGIN
    INSERT INTO chat_facets SELECT folder_id,kind,camera,lens,1,favorite FROM chat_asset_facets WHERE id=NEW.id
    ON CONFLICT(folder_id,kind,camera,lens) DO UPDATE SET items=items+1,favorites=favorites+excluded.favorites;
END;

CREATE TRIGGER chat_asset_remove BEFORE DELETE ON assets BEGIN
    UPDATE chat_facets SET items=items-1,favorites=favorites-OLD.is_favorite WHERE
      (folder_id,kind,camera,lens)=(SELECT folder_id,kind,camera,lens FROM chat_asset_facets WHERE id=OLD.id);
    DELETE FROM chat_facets WHERE folder_id=OLD.folder_id AND kind=OLD.kind AND items=0;
END;

CREATE TRIGGER chat_asset_change AFTER UPDATE OF folder_id,kind,is_hidden,deleted_at_ms,is_favorite ON assets
WHEN (OLD.folder_id,OLD.kind,OLD.is_hidden,OLD.deleted_at_ms,OLD.is_favorite) IS NOT
     (NEW.folder_id,NEW.kind,NEW.is_hidden,NEW.deleted_at_ms,NEW.is_favorite) BEGIN
    UPDATE chat_facets SET items=items-1,favorites=favorites-OLD.is_favorite
      WHERE OLD.is_hidden=0 AND OLD.deleted_at_ms IS NULL AND folder_id=OLD.folder_id AND kind=OLD.kind
        AND camera=coalesce((SELECT trim(camera_model) FROM deterministic_photo_meta WHERE asset_id=OLD.id),'')
        AND lens=coalesce((SELECT trim(lens_model) FROM deterministic_photo_meta WHERE asset_id=OLD.id),'');
    DELETE FROM chat_facets WHERE folder_id=OLD.folder_id AND kind=OLD.kind AND items=0;
    INSERT INTO chat_facets SELECT folder_id,kind,camera,lens,1,favorite FROM chat_asset_facets WHERE id=NEW.id
    ON CONFLICT(folder_id,kind,camera,lens) DO UPDATE SET items=items+1,favorites=favorites+excluded.favorites;
END;

CREATE TRIGGER chat_gear_add AFTER INSERT ON deterministic_photo_meta
BEGIN
    UPDATE chat_facets SET items=items-1,favorites=favorites-(SELECT is_favorite FROM assets WHERE id=NEW.asset_id)
      WHERE (folder_id,kind)=(SELECT folder_id,kind FROM chat_asset_facets WHERE id=NEW.asset_id)
        AND camera='' AND lens='';
    DELETE FROM chat_facets WHERE folder_id=(SELECT folder_id FROM assets WHERE id=NEW.asset_id) AND items=0;
    INSERT INTO chat_facets SELECT folder_id,kind,camera,lens,1,favorite FROM chat_asset_facets WHERE id=NEW.asset_id
    ON CONFLICT(folder_id,kind,camera,lens) DO UPDATE SET items=items+1,favorites=favorites+excluded.favorites;
END;

CREATE TRIGGER chat_gear_remove AFTER DELETE ON deterministic_photo_meta
BEGIN
    UPDATE chat_facets SET items=items-1,favorites=favorites-(SELECT is_favorite FROM assets WHERE id=OLD.asset_id)
      WHERE (folder_id,kind)=(SELECT folder_id,kind FROM chat_asset_facets WHERE id=OLD.asset_id)
        AND camera=trim(coalesce(OLD.camera_model,'')) AND lens=trim(coalesce(OLD.lens_model,''));
    DELETE FROM chat_facets WHERE folder_id=(SELECT folder_id FROM assets WHERE id=OLD.asset_id) AND items=0;
    INSERT INTO chat_facets SELECT folder_id,kind,camera,lens,1,favorite FROM chat_asset_facets WHERE id=OLD.asset_id
    ON CONFLICT(folder_id,kind,camera,lens) DO UPDATE SET items=items+1,favorites=favorites+excluded.favorites;
END;

CREATE TRIGGER chat_gear_change AFTER UPDATE OF camera_model,lens_model ON deterministic_photo_meta
WHEN (OLD.camera_model,OLD.lens_model) IS NOT (NEW.camera_model,NEW.lens_model) BEGIN
    UPDATE chat_facets SET items=items-1,favorites=favorites-(SELECT is_favorite FROM assets WHERE id=OLD.asset_id)
      WHERE (folder_id,kind)=(SELECT folder_id,kind FROM chat_asset_facets WHERE id=OLD.asset_id)
        AND camera=trim(coalesce(OLD.camera_model,'')) AND lens=trim(coalesce(OLD.lens_model,''));
    DELETE FROM chat_facets WHERE folder_id=(SELECT folder_id FROM assets WHERE id=OLD.asset_id) AND items=0;
    INSERT INTO chat_facets SELECT folder_id,kind,camera,lens,1,favorite FROM chat_asset_facets WHERE id=OLD.asset_id
    ON CONFLICT(folder_id,kind,camera,lens) DO UPDATE SET items=items+1,favorites=favorites+excluded.favorites;
END;
