//! Transactional undo. Snapshot only the people and faces touched by this
//! edit. Refuse to overwrite any later change, including background indexing.
use crate::error::{DbError, DbResult};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Default)]
pub struct Scope {
    pub people: Vec<String>,
    pub faces: Vec<String>,
}
#[derive(Serialize, Deserialize, PartialEq)]
struct Snapshot {
    people: String,
    faces: String,
    centers: String,
    dismissed: String,
    excluded: String,
    pending_choices: String,
    albums: String,
}
fn snapshot(db: &Connection, scope: &Scope) -> DbResult<Snapshot> {
    let ids = serde_json::to_string(&scope.people)?;
    let fids = serde_json::to_string(&scope.faces)?;
    let query = |sql: &str| db.query_row(sql, [&ids], |r| r.get::<_, String>(0));
    Ok(Snapshot {
        people:query("SELECT json_group_array(json_array(id,name,is_hidden,is_pinned,cover_face_id,centroid_vector_id,created_at_ms,updated_at_ms) ORDER BY id)
        FROM people WHERE id IN (SELECT value FROM json_each(?1))")?,
        faces:db.query_row("SELECT json_group_array(json_array(id,person_id,assigned_by,updated_at_ms,ignored) ORDER BY id)
        FROM faces WHERE person_id IN (SELECT value FROM json_each(?1)) OR id IN (SELECT value FROM json_each(?2))",
        params![ids,fids],|r|r.get(0))?,
        centers:query("SELECT json_group_array(json_array(person_id,face_count,hex(centroid_blob),updated_at_ms) ORDER BY person_id)
        FROM person_centroids WHERE person_id IN (SELECT value FROM json_each(?1))")?,
        dismissed:query("SELECT json_group_array(json_array(person_a,person_b,created_at_ms) ORDER BY person_a,person_b)
        FROM person_merge_dismissals WHERE person_a IN (SELECT value FROM json_each(?1)) OR person_b IN (SELECT value FROM json_each(?1))")?,
        excluded:query("SELECT json_group_array(json_array(person_a,person_b) ORDER BY person_a,person_b)
        FROM people_auto_exclusions WHERE person_a IN (SELECT value FROM json_each(?1)) OR person_b IN (SELECT value FROM json_each(?1))")?,
        pending_choices:query("SELECT json_group_array(json_array(asset_id,slot,person_id) ORDER BY asset_id,slot)
        FROM previous_face_choices WHERE person_id IN (SELECT value FROM json_each(?1))")?,
        albums:query("SELECT json_group_array(json_array(id,request_json) ORDER BY id)
        FROM smart_albums WHERE EXISTS (SELECT 1 FROM json_tree(request_json) WHERE atom IN (SELECT value FROM json_each(?1)))")?,
    })
}

/// Resolve chains *before* moving any faces. Every source appears once,
/// and every destination survives. This lets the caller recheck all pairs
/// in a connected group and recompute each centroid just once.
pub fn reviewed_plan(groups: &[(String, Vec<String>)]) -> DbResult<Vec<(String, Vec<String>)>> {
    use std::collections::BTreeMap;
    let mut parents = BTreeMap::new();
    let invalid = || {
        DbError::InvalidArgument("Conflicting selections. Review these matches separately.".into())
    };
    for (keep, ids) in groups {
        for id in ids {
            if parents.insert(id, keep).is_some() {
                return Err(invalid());
            }
        }
    }
    let mut result = BTreeMap::<String, Vec<String>>::new();
    for (id, mut keep) in &parents {
        let mut depth = 1;
        while let Some(next) = parents.get(keep) {
            depth += 1;
            if depth > parents.len() {
                return Err(invalid());
            }
            keep = next;
        }
        result
            .entry((*keep).clone())
            .or_default()
            .push((*id).clone());
    }
    Ok(result.into_iter().collect())
}

pub fn record<T>(
    db: &Connection,
    label: &str,
    mut scope: Scope,
    apply: impl FnOnce(&Connection, &mut Scope) -> DbResult<T>,
) -> DbResult<T> {
    super::with_savepoint(db, "people_edit", || {
        let before = snapshot(db, &scope)?;
        let result = apply(db, &mut scope)?;
        let after = snapshot(db, &scope)?;
        if after != before {
            db.execute("INSERT INTO people_history(label,created_at_ms,scope,before_json,after_json) VALUES (?1,?2,?3,?4,?5)",
                params![label,super::now_ms(),serde_json::to_string(&scope)?,serde_json::to_string(&before)?,serde_json::to_string(&after)?])?;
            db.execute("DELETE FROM people_history WHERE id NOT IN (SELECT id FROM people_history ORDER BY id DESC LIMIT 20)",[])?;
        }
        Ok(result)
    })
}
/// Capture both the most recent insert and the last remaining undo entry.
/// A reviewer can undo while clustering is computing outside the DB writer.
pub fn revision(db: &Connection) -> DbResult<(i64, i64)> {
    Ok(db.query_row(
        "SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name='people_history'),0),
                COALESCE((SELECT MAX(id) FROM people_history),0)",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?)
}

pub fn latest(db: &Connection) -> DbResult<Option<(i64, String)>> {
    Ok(db
        .query_row(
            "SELECT id,label FROM people_history ORDER BY id DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}
fn unchanged(db: &Connection, scope: &Scope, committed: &Snapshot) -> DbResult<bool> {
    let mut current = snapshot(db, scope)?;
    // Additional exclusions created by undoing newer merges should survive.
    current.excluded.clone_from(&committed.excluded);
    Ok(&current == committed)
}

/// Only discard the stale top record, never a newer or still usable undo.
/// This does not change people, albums, exclusions or assignments.
pub fn skip_stale(db: &Connection, id: i64) -> DbResult<()> {
    super::with_savepoint(db, "skip_people_history", || {
        let entry = db
            .query_row(
                "SELECT id,scope,after_json FROM people_history ORDER BY id DESC LIMIT 1",
                [],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()?;
        if let Some((key, scope, after)) = entry {
            if key == id
                && !unchanged(
                    db,
                    &serde_json::from_str(&scope)?,
                    &serde_json::from_str(&after)?,
                )?
            {
                db.execute("DELETE FROM people_history WHERE id=?1", [id])?;
                return Ok(());
            }
        }
        Err(DbError::InvalidArgument(
            "History changed or this edit can still be undone. Refresh People.".into(),
        ))
    })
}

pub const STALE_EDIT: &str =
    "Later changes prevent undoing this edit. You can skip this history entry.";

pub fn undo(db: &Connection, id: i64) -> DbResult<()> {
    super::with_savepoint(db, "undo_people", || {
        let fail = || {
            DbError::InvalidArgument(
                "People have changed since this edit. Refresh before trying again.".to_string(),
            )
        };
        let (key,scope,before,after)=db.query_row("SELECT id,scope,before_json,after_json FROM people_history ORDER BY id DESC LIMIT 1",[],
            |r|Ok((r.get::<_,i64>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?))).optional()?.ok_or_else(fail)?;
        let scope: Scope = serde_json::from_str(&scope)?;
        let old: Snapshot = serde_json::from_str(&before)?;
        let committed: Snapshot = serde_json::from_str(&after)?;
        if key != id {
            return Err(fail());
        }
        if !unchanged(db, &scope, &committed)? {
            return Err(DbError::InvalidArgument(STALE_EDIT.into()));
        }
        let ids = serde_json::to_string(&scope.people)?;
        db.execute("INSERT INTO people(id,name,is_hidden,is_pinned,cover_face_id,centroid_vector_id,created_at_ms,updated_at_ms)
            SELECT value->>0,value->>1,value->>2,value->>3,value->>4,value->>5,value->>6,value->>7 FROM json_each(?1) WHERE true
            ON CONFLICT(id) DO UPDATE SET name=excluded.name,is_hidden=excluded.is_hidden,is_pinned=excluded.is_pinned,
            cover_face_id=excluded.cover_face_id,updated_at_ms=excluded.updated_at_ms",[&old.people])?;
        db.execute("UPDATE faces SET person_id=j.value->>1,assigned_by=j.value->>2,updated_at_ms=j.value->>3,ignored=j.value->>4
            FROM json_each(?1) j WHERE faces.id=j.value->>0",[&old.faces])?;
        db.execute("UPDATE previous_face_choices SET person_id=j.value->>2 FROM json_each(?1) j
            WHERE previous_face_choices.asset_id=j.value->>0 AND previous_face_choices.slot=j.value->>1",[old.pending_choices])?;
        db.execute(
            "DELETE FROM people_auto_exclusions WHERE (person_a,person_b) IN
            (SELECT value->>0,value->>1 FROM json_each(?1))",
            [committed.excluded],
        )?;
        db.execute(
            "INSERT OR IGNORE INTO people_auto_exclusions(person_a,person_b)
            SELECT value->>0,value->>1 FROM json_each(?1)",
            [old.excluded],
        )?;
        db.execute("DELETE FROM people WHERE id IN (SELECT value FROM json_each(?1)) AND id NOT IN (SELECT value->>0 FROM json_each(?2))",params![ids,old.people])?;
        db.execute(
            "DELETE FROM person_centroids WHERE person_id IN (SELECT value FROM json_each(?1))",
            [&ids],
        )?;
        db.execute("INSERT INTO person_centroids(person_id,face_count,centroid_blob,updated_at_ms) SELECT value->>0,value->>1,unhex(value->>2),value->>3 FROM json_each(?1)",[old.centers])?;
        db.execute("DELETE FROM person_merge_dismissals WHERE person_a IN (SELECT value FROM json_each(?1)) OR person_b IN (SELECT value FROM json_each(?1))",[&ids])?;
        db.execute("INSERT INTO person_merge_dismissals(person_a,person_b,created_at_ms) SELECT value->>0,value->>1,value->>2 FROM json_each(?1)",[old.dismissed])?;
        db.execute("UPDATE smart_albums SET request_json=j.value->>1 FROM json_each(?1) j WHERE smart_albums.id=j.value->>0",[old.albums])?;
        // If separate identities were restored, keep them separate on the
        // next automatic pass. A direct, intentional merge is still possible.
        // Each former group is tiny even when the batch touches many people.
        db.execute("WITH members AS MATERIALIZED (
            SELECT DISTINCT j.value->>1 AS merged, f.person_id AS restored
            FROM json_each(?1) j JOIN faces f ON f.id=j.value->>0
            WHERE j.value->>1 IS NOT NULL AND f.person_id IS NOT NULL
              AND EXISTS(SELECT 1 FROM people_history WHERE id=?2 AND label IN ('Automatic merges','Merge people'))
        ) INSERT OR IGNORE INTO people_auto_exclusions(person_a,person_b)
          SELECT a.restored,b.restored FROM members a JOIN members b
            ON b.merged=a.merged AND a.restored<b.restored",params![committed.faces,key])?;
        db.execute("DELETE FROM people_history WHERE id=?1", [key])?;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn protected_merges_use_the_same_unicode_names_as_review() -> DbResult<()> {
        let mut db = Connection::open_in_memory()?;
        crate::migrations::run_migrations(&mut db)?;
        db.execute_batch(
            "INSERT INTO people(id,name,is_hidden,created_at_ms,updated_at_ms) VALUES
             ('p','Ánh',0,1,1),('q',' ánh ',0,1,1),('r','Anh',0,1,1),('z','Ánh',1,1,1);",
        )?;
        let sources = ["q".into(), "r".into(), "z".into()];
        crate::repo::people::merge_people(&db, &sources, "p", 2, true)?;
        let exists = |id| crate::repo::people::get_person_admin_unfiltered(&db, id);
        assert!(exists("q")?.is_none());
        assert!(exists("r")?.is_some());
        assert!(exists("z")?.is_some());
        assert_eq!(exists("p")?.unwrap().name.as_deref(), Some("Ánh"));
        Ok(())
    }

    #[test]
    fn one_undo_restores_all_reviewed_groups_and_late_conflicts_roll_back() -> DbResult<()> {
        let mut db = Connection::open_in_memory()?;
        crate::migrations::run_migrations(&mut db)?;
        let groups = vec![
            ("a".into(), vec!["b".into()]),
            ("b".into(), vec!["c".into()]),
            ("d".into(), vec!["e".into()]),
        ];
        let plan = reviewed_plan(&groups)?;
        assert_eq!(
            plan,
            vec![
                ("a".into(), vec!["b".into(), "c".into()]),
                ("d".into(), vec!["e".into()])
            ]
        );
        assert!(reviewed_plan(&[
            ("a".into(), vec!["b".into()]),
            ("b".into(), vec!["a".into()])
        ])
        .is_err());
        let ids = vec!["a", "b", "c", "d", "e"];
        for id in &ids {
            db.execute(
                "INSERT INTO people(id,created_at_ms,updated_at_ms) VALUES (?1,1,1)",
                [id],
            )?;
        }
        let count = || db.query_row("SELECT COUNT(*) FROM people", [], |r| r.get::<_, i64>(0));
        let apply = |fail: bool| {
            record(
                &db,
                "Merge people",
                Scope {
                    people: ids.iter().map(|s| s.to_string()).collect(),
                    faces: vec![],
                },
                |db, _| {
                    for (keep, sources) in &plan {
                        if fail && keep == "d" {
                            return Err(DbError::InvalidArgument("selection changed".into()));
                        }
                        crate::repo::people::merge_people(db, sources, keep, 2, true)?;
                    }
                    Ok(())
                },
            )
        };
        assert!(apply(true).is_err());
        assert_eq!(count()?, 5);
        assert!(latest(&db)?.is_none());
        apply(false)?;
        assert_eq!(count()?, 2);
        undo(&db, latest(&db)?.unwrap().0)?;
        assert_eq!(count()?, 5);
        assert!(latest(&db)?.is_none());
        Ok(())
    }

    #[test]
    fn undo_people_preserves_faces_and_refuses_stale_writes() -> DbResult<()> {
        let mut db = Connection::open_in_memory()?;
        crate::migrations::run_migrations(&mut db)?;
        db.execute_batch("INSERT INTO folders(id,name,root_path,created_at_ms,updated_at_ms) VALUES('f','F','/f',1,1);
          INSERT INTO assets(id,folder_id,kind,capture_at_ms,created_at_ms,updated_at_ms) VALUES('a','f','photo',1,1,1);
          INSERT INTO people(id,name,created_at_ms,updated_at_ms) VALUES('p','Ann',1,1),('q',NULL,1,1);
          INSERT INTO person_centroids VALUES('q',1,X'1234',1);
          INSERT INTO faces(id,asset_id,person_id,bbox_x,bbox_y,bbox_w,bbox_h,det_score,assigned_by,created_at_ms,updated_at_ms) VALUES('face','a','q',0,0,1,1,0.9,'auto',1,1)")?;
        db.execute("INSERT INTO assets(id,folder_id,kind,capture_at_ms,created_at_ms,updated_at_ms) VALUES('b','f','photo',2,2,2)",[])?;
        db.execute("INSERT INTO faces(id,asset_id,person_id,bbox_x,bbox_y,bbox_w,bbox_h,det_score,assigned_by,created_at_ms,updated_at_ms) VALUES('cover','b','p',0,0,1,1,0.9,'auto',1,1)",[])?;
        use truongphoto_core::RbacScope;
        let list = |s| crate::repo::people::named_people(&db, &s);
        assert!(list(RbacScope::RestrictedFolders(vec!["other".into()]))?.is_empty());
        assert_eq!(
            list(RbacScope::RestrictedFolders(vec!["f".into()]))?[0].name,
            "Ann"
        );
        db.execute("UPDATE assets SET is_hidden=1 WHERE id='b'", [])?;
        assert!(list(RbacScope::AdminAll)?.is_empty());
        db.execute("UPDATE assets SET is_hidden=0 WHERE id='b'", [])?;
        let scope = || Scope {
            people: vec!["p".into(), "q".into()],
            faces: vec![],
        };
        record(&db, "Automatic merges", scope(), |db, _| {
            crate::repo::people::merge_people(db, &["q".into()], "p", 2, true)
        })?;
        undo(&db, latest(&db)?.unwrap().0)?;
        assert!(crate::repo::insights::list_person_merge_dismissals(&db)?
            .contains(&("p".to_string(), "q".to_string())));
        assert_eq!(
            db.query_row("SELECT person_id FROM faces WHERE id='face'", [], |r| {
                r.get::<_, String>(0)
            })?,
            "q"
        );
        assert_eq!(
            db.query_row("SELECT hex(centroid_blob) FROM person_centroids", [], |r| r
                .get::<_, String>(0))?,
            "1234"
        );
        let protected =
            crate::repo::people::merge_people(&db, &["q".into()], "p", 3, true)?.unwrap();
        assert_eq!(protected.1, 0);
        assert!(crate::repo::people::get_person_admin_unfiltered(&db, "q")?.is_some());
        // Moving q into r must not lose the block with p or a pending manual choice.
        db.execute(
            "INSERT INTO people(id,created_at_ms,updated_at_ms) VALUES ('r',1,1)",
            [],
        )?;
        db.execute(
            "INSERT INTO previous_face_choices VALUES('a','q',42,0,0,1,1,0)",
            [],
        )?;
        record(
            &db,
            "Merge people",
            Scope {
                people: vec!["q".into(), "r".into()],
                faces: vec![],
            },
            |db, _| crate::repo::people::merge_people(db, &["q".into()], "r", 3, false),
        )?;
        let excluded = || crate::repo::insights::list_person_merge_dismissals(&db);
        let pending = || {
            db.query_row("SELECT person_id FROM previous_face_choices", [], |r| {
                r.get::<_, String>(0)
            })
        };
        assert!(excluded()?.contains(&("p".into(), "r".into())));
        assert_eq!(pending()?, "r");
        undo(&db, latest(&db)?.unwrap().0)?;
        assert!(excluded()?.contains(&("p".into(), "q".into())));
        assert!(!excluded()?.contains(&("p".into(), "r".into())));
        assert_eq!(pending()?, "q");
        // Explicit group edits can override a decision to undo.
        record(&db, "Merge people", scope(), |db, _| {
            crate::repo::people::merge_people(db, &["q".into()], "p", 4, false)
        })?;
        assert!(crate::repo::people::get_person_admin_unfiltered(&db, "q")?.is_none());
        undo(&db, latest(&db)?.unwrap().0)?;
        db.execute("DELETE FROM people_auto_exclusions", [])?;
        db.execute("UPDATE faces SET asset_id='a' WHERE id='cover'", [])?;
        let protected =
            crate::repo::people::merge_people(&db, &["q".into()], "p", 5, true)?.unwrap();
        assert_eq!(
            protected.1, 0,
            "People in the same photo must stay separate"
        );
        record(&db, "Edit", scope(), |db, _| {
            Ok(db.execute("UPDATE people SET name='Bob' WHERE id='p'", [])?)
        })?;
        let blocked = latest(&db)?.unwrap().0;
        assert!(skip_stale(&db, blocked).is_err());
        db.execute("UPDATE people SET name='Carol' WHERE id='p'", [])?;
        assert!(undo(&db, blocked).is_err());
        assert!(skip_stale(&db, blocked + 1).is_err());
        skip_stale(&db, blocked)?;
        assert!(latest(&db)?.is_none_or(|(id, _)| id < blocked));
        assert_eq!(
            db.query_row("SELECT name FROM people WHERE id='p'", [], |r| r
                .get::<_, String>(0))?,
            "Carol"
        );
        Ok(())
    }
}
