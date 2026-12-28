//! Profile detail is a single query, not a whole-library merge review.
//! Retain only the best candidates and their independent samples. Stream
//! other averages twice if needed, including competitors with different names.

use super::*;
use std::sync::atomic::Ordering;
use truongphoto_db::{
    rusqlite::{Connection, OptionalExtension},
    DbResult,
};

/// `GET /api/people/{id}/lookalikes` (RequireAdmin)
pub async fn person_lookalikes(
    RequireAdmin(_auth): RequireAdmin,
    State(state): State<Arc<AppState>>,
    AxumPath(person_id): AxumPath<String>,
) -> Result<Json<PersonMergeSuggestionsResponse>, AppError> {
    let memo = &state.resources.insights.lookalikes;
    let _building = memo.building.lock().await;
    let generation = state.db.people_generation();
    if let Some(hit) = memo.get(&person_id, generation) {
        return Ok(Json(hit));
    }
    // This is an optional request on opening a profile. Keep ordinary
    // photo browsing available while chat or a game has priority.
    if state.resources.constrained() || state.resources.busy() {
        return Ok(Json(PersonMergeSuggestionsResponse::default()));
    }
    let epoch = state.resources.release_epoch.load(Ordering::Acquire);
    let host = state.clone();
    let id = person_id.clone();
    let disconnected = tokio_util::sync::CancellationToken::new();
    let _request = disconnected.clone().drop_guard();
    let selected = state
        .db
        .read(move |conn| {
            let stop = || {
                disconnected.is_cancelled()
                    || host.shutdown_token.is_cancelled()
                    || host.resources.constrained()
                    || host.resources.busy()
                    || epoch != host.resources.release_epoch.load(Ordering::Acquire)
            };
            let snapshot = conn.unchecked_transaction()?;
            select_lookalikes(&snapshot, &id, host.ai.faces_index(), &stop)
        })
        .await?;
    let Some(items) = selected else {
        return Ok(Json(PersonMergeSuggestionsResponse::default()));
    };
    let response = PersonMergeSuggestionsResponse { items };
    if generation == state.db.people_generation()
        && !state.resources.constrained()
        && epoch == state.resources.release_epoch.load(Ordering::Acquire)
    {
        memo.put(person_id, generation, &response);
    }
    Ok(Json(response))
}

struct Candidate {
    id: String,
    center: Vec<f32>,
    similarity: f32,
    votes: Vec<(Vec<f32>, f32)>,
    read: usize,
}

impl Candidate {
    fn rank(a: &Self, b: &Self) -> std::cmp::Ordering {
        b.similarity.total_cmp(&a.similarity).then(a.id.cmp(&b.id))
    }

    fn confidence(&self) -> f32 {
        if self.votes.len() < 2 {
            0.0
        } else {
            self.votes.len() as f32 / self.read as f32
        }
    }
}

// Same visible profiles as PeopleGraph::from_db, without fetching every
// cover, face count, sample set and co-occurrence bitmap.
const VISIBLE_CENTERS: &str =
    "SELECT p.id, c.centroid_blob, p.name FROM person_centroids c JOIN people p ON p.id=c.person_id
     WHERE p.id!=?1 AND p.is_hidden=0
       AND EXISTS(SELECT 1 FROM faces f JOIN assets a ON a.id=f.asset_id
                  WHERE f.person_id=p.id AND f.ignored=0 AND a.is_hidden=0 AND a.deleted_at_ms IS NULL)";

const TOGETHER_OR_DISMISSED: &str = "SELECT EXISTS(
        SELECT 1 FROM faces a JOIN faces b ON b.asset_id=a.asset_id
        WHERE a.person_id=?1 AND b.person_id=?2
        UNION ALL SELECT 1 FROM person_merge_dismissals
          WHERE person_a=MIN(?1,?2) AND person_b=MAX(?1,?2)
        UNION ALL SELECT 1 FROM people_auto_exclusions
          WHERE person_a=MIN(?1,?2) AND person_b=MAX(?1,?2)
     )";

fn normalized_center(
    row: &truongphoto_db::rusqlite::Row<'_>,
    dim: usize,
) -> truongphoto_db::rusqlite::Result<Option<Vec<f32>>> {
    // Borrow the SQLite blob. Keep a single decoded row for comparisons.
    let truongphoto_db::rusqlite::types::ValueRef::Blob(bytes) = row.get_ref(1)? else {
        return Ok(None);
    };
    if bytes.len() != dim * std::mem::size_of::<f32>() {
        return Ok(None);
    }
    Ok(decode_centroid_le(bytes).map(|mut center| {
        truongphoto_ai::vector::flat_store::normalize_in_place(&mut center);
        center
    }))
}

fn select_lookalikes(
    conn: &Connection,
    id: &str,
    faces: &HybridVectorIndex,
    stop: &dyn Fn() -> bool,
) -> DbResult<Option<Vec<PersonMergeSuggestion>>> {
    if stop() {
        return Ok(None);
    }
    let scope = RbacScope::AdminAll;
    let Some(target) = repo::people::summaries_by_id(conn, &scope, &[id.to_owned()], false)?.pop()
    else {
        return Ok(Some(vec![]));
    };
    let center = conn
        .query_row(
            "SELECT centroid_blob FROM person_centroids WHERE person_id=?1",
            [id],
            |r| r.get::<_, Vec<u8>>(0),
        )
        .optional()?;
    let Some(target_vec) = center.as_deref().and_then(decode_centroid_le) else {
        return Ok(Some(vec![]));
    };
    let target_vec = l2_normalize(&target_vec);
    let target_name = name_key(target.name.as_deref());
    let mut centers = conn.prepare_cached(VISIBLE_CENTERS)?;
    let mut blocked = conn.prepare_cached(TOGETHER_OR_DISMISSED)?;
    let mut shortlist = Vec::with_capacity(MAX_LOOKALIKES * 2);
    {
        let mut rows = centers.query([id])?;
        while let Some(row) = rows.next()? {
            if stop() {
                return Ok(None);
            }
            let Some(center) = normalized_center(row, target_vec.len())? else {
                continue;
            };
            let similarity = dot(&center, &target_vec);
            if !similarity.is_finite() || similarity < LOOKALIKE_MIN_SIMILARITY {
                continue;
            }
            let name = name_key(row.get::<_, Option<String>>(2)?.as_deref());
            if name.is_some() && name != target_name {
                continue;
            }
            let other = row.get::<_, String>(0)?;
            if blocked.query_row([id, &other], |r| r.get::<_, bool>(0))? {
                continue;
            }
            shortlist.push(Candidate {
                id: other,
                center,
                similarity,
                votes: Vec::new(),
                read: 0,
            });
            if shortlist.len() == MAX_LOOKALIKES * 2 {
                shortlist.select_nth_unstable_by(MAX_LOOKALIKES, Candidate::rank);
                shortlist.truncate(MAX_LOOKALIKES);
            }
        }
    }
    if shortlist.is_empty() {
        return Ok(Some(vec![]));
    }
    shortlist.sort_unstable_by(Candidate::rank);
    shortlist.truncate(MAX_LOOKALIKES);
    let ids: Vec<_> = shortlist.iter().map(|c| c.id.clone()).collect();
    let samples =
        repo::people::sample_face_vector_ids_for(conn, AGREEMENT_SAMPLE_FACES, Some(&ids))?;
    for candidate in &mut shortlist {
        if stop() {
            return Ok(None);
        }
        for &slot in samples.get(&candidate.id).into_iter().flatten() {
            if !faces.has_embedding(slot) {
                continue;
            }
            let Some(face) = faces.flat().get_f32(slot) else {
                continue;
            };
            candidate.read += 1;
            let face = l2_normalize(&face);
            let score = dot(&face, &target_vec);
            if score >= AGREEMENT_MIN_FACE_SIMILARITY {
                candidate.votes.push((face, score));
            }
        }
    }
    // As in closest_people, a sample only votes when the winner leads every
    // other eligible centroid by the required margin. Losing votes never return.
    let mut rows = centers.query([id])?;
    while shortlist.iter().any(|c| c.votes.len() >= 2) {
        let Some(row) = rows.next()? else {
            break;
        };
        if stop() {
            return Ok(None);
        }
        let other = row.get::<_, String>(0)?;
        let Some(center) = normalized_center(row, target_vec.len())? else {
            continue;
        };
        for candidate in &mut shortlist {
            if candidate.votes.len() < 2
                || other == candidate.id
                || dot(&center, &candidate.center) < AGREEMENT_COMPETITOR_SIMILARITY
            {
                continue;
            }
            candidate
                .votes
                .retain(|(face, score)| *score - dot(face, &center) >= AGREEMENT_MARGIN);
        }
    }
    if stop() {
        return Ok(None);
    }
    let mut summaries: HashMap<_, _> = repo::people::summaries_by_id(conn, &scope, &ids, false)?
        .into_iter()
        .map(|p| (p.id.clone(), p))
        .collect();
    Ok(Some(
        shortlist
            .into_iter()
            .filter_map(|candidate| {
                Some(PersonMergeSuggestion {
                    keep: target.clone(),
                    merge: summaries.remove(&candidate.id)?,
                    similarity: candidate.similarity,
                    confidence: candidate.confidence(),
                })
            })
            .collect(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use truongphoto_ai::encode_centroid_le;
    use truongphoto_db::rusqlite::params;

    #[test]
    fn profile_votes_match_full_review_and_preserve_exclusions() -> anyhow::Result<()> {
        let mut db = Connection::open_in_memory()?;
        truongphoto_db::migrations::run_migrations(&mut db)?;
        db.execute("INSERT INTO folders(id,name,root_path,created_at_ms,updated_at_ms) VALUES('f','F','/f',1,1)",[])?;
        let root = tempfile::tempdir()?;
        let faces = HybridVectorIndex::open_deferred(root.path(), "faces", 2)?;
        let mut slot = 0_u32;
        for (id, name, center) in [
            ("target", Some("Ann"), [1., 0.]),
            ("possible", None, [0.8, 0.6]),
            ("together", None, [0.6, 0.8]),
            ("different", None, [0.6, 0.8]),
            ("undo", None, [0.6, 0.8]),
            ("hidden", None, [1., 0.]),
            ("named", Some("Other"), [0.6, 0.8]),
        ] {
            db.execute("INSERT INTO people(id,name,is_hidden,created_at_ms,updated_at_ms) VALUES(?1,?2,?3,1,1)",
                params![id,name,id=="hidden"])?;
            repo::ai::upsert_person_centroid(&db, id, 2, &encode_centroid_le(&center), 1)?;
            for n in 0..2 {
                let asset = if id == "together" {
                    format!("target{n}")
                } else {
                    format!("{id}{n}")
                };
                db.execute("INSERT OR IGNORE INTO assets(id,folder_id,kind,capture_at_ms,created_at_ms,updated_at_ms) VALUES(?1,'f','photo',1,1,1)",[&asset])?;
                db.execute("INSERT INTO faces(id,asset_id,person_id,vector_id,bbox_x,bbox_y,bbox_w,bbox_h,det_score,assigned_by,created_at_ms,updated_at_ms)
                    VALUES(?1,?2,?3,?4,0,0,1,1,0.9,'auto',1,1)",params![format!("face{slot}"), asset, id,slot])?;
                faces.add(slot, &[1., 0.])?;
                slot += 1;
            }
        }
        repo::insights::dismiss_person_merge(&db, "target", "different", 1)?;
        db.execute(
            "INSERT INTO people_auto_exclusions(person_a,person_b) VALUES ('target','undo')",
            [],
        )?;
        for expected in [1.0, 0.0] {
            let graph = PeopleGraph::from_db(&db)?;
            let find = |id: &str| graph.people.iter().position(|p| p.id == id).unwrap();
            let confidence =
                Agreement::new(&graph, &faces).towards(find("possible"), find("target"), 2);
            assert_eq!(confidence, expected);
            let items = select_lookalikes(&db, "target", &faces, &|| false)?.unwrap();
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].merge.id, "possible");
            assert_eq!(items[0].confidence, confidence);
            // A differently named person cannot be suggested but can still
            // make a vote ambiguous.
            repo::ai::upsert_person_centroid(&db, "named", 2, &encode_centroid_le(&[1., 0.]), 2)?;
        }
        // Hidden and restorable photos are excluded from visible examples but
        // still block the exact same pair at review and at commit time.
        db.execute_batch(
            "INSERT INTO assets(id,folder_id,kind,is_hidden,capture_at_ms,created_at_ms,updated_at_ms)
                VALUES('together-hidden','f','photo',1,1,1,1);
             INSERT INTO faces(id,asset_id,person_id,bbox_x,bbox_y,bbox_w,bbox_h,det_score,assigned_by,created_at_ms,updated_at_ms)
                VALUES('kept-a','together-hidden','target',0,0,0.3,0.3,0.9,'manual',1,1),
                      ('kept-b','together-hidden','possible',0.6,0,0.3,0.3,0.9,'manual',1,1);"
        )?;
        for deleted in [false, true] {
            if deleted {
                db.execute(
                    "UPDATE assets SET is_hidden=0,deleted_at_ms=7 WHERE id='together-hidden'",
                    [],
                )?;
            }
            let graph = PeopleGraph::from_db(&db)?;
            let index = |name: &str| graph.people.iter().position(|p| p.id == name).unwrap();
            assert!(graph.seen_together(index("target"), index("possible")));
            assert!(select_lookalikes(&db, "target", &faces, &|| false)?
                .unwrap()
                .is_empty());
            assert!(!repo::people::review_examples(&db, "target")?.contains(&"kept-a".to_string()));
        }
        assert!(select_lookalikes(&db, "target", &faces, &|| true)?.is_none());
        assert!(!faces.graph_loaded());
        Ok(())
    }
}
