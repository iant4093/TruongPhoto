//! Small, replayable SQLite outbox for vector files. Worker lock serializes
//! consumers. An intervening rescan gets a fresh sequence number so an old
//! acknowledgement cannot remove the newer delete.
use crate::state::AppState;
use std::{collections::BTreeMap, sync::Arc};
use truongphoto_ai::{decode_centroid_le, encode_centroid_le};
use truongphoto_core::AiTier;
use truongphoto_db::{
    rusqlite::{params, Connection},
    DbResult,
};

pub fn enqueue(db: &Connection, namespace: &str, slot: u32, vector: &[f32]) -> DbResult<()> {
    db.execute(
        "INSERT OR REPLACE INTO vector_log(namespace,slot,payload) VALUES(?1,?2,?3)",
        params![namespace, slot, encode_centroid_le(vector)],
    )?;
    Ok(())
}

type Entries = BTreeMap<String, Vec<(u32, Option<Vec<u8>>)>>;

/// Return false when a higher priority task interrupted recovery. Each
/// acknowledged batch is durable, so the next tick resumes where it left off.
pub async fn drain(state: &Arc<AppState>) -> anyhow::Result<bool> {
    let epoch = state
        .resources
        .analysis_epoch
        .load(std::sync::atomic::Ordering::Acquire);
    let paused = || super::worker::analysis_interrupted(state, epoch);
    loop {
        if paused() {
            return Ok(false);
        }
        let (last, changes) = state
            .db
            .read(|db| {
                let mut stmt = db.prepare(
                    "SELECT seq,namespace,slot,payload FROM vector_log ORDER BY seq LIMIT 512",
                )?;
                let mut rows = stmt.query([])?;
                let mut last = 0_i64;
                let mut changes = Entries::new();
                while let Some(row) = rows.next()? {
                    last = row.get(0)?;
                    changes
                        .entry(row.get(1)?)
                        .or_default()
                        .push((row.get(2)?, row.get(3)?));
                }
                Ok((last, changes))
            })
            .await?;
        if last == 0 {
            break;
        }
        let owner = Arc::clone(state);
        tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            for (namespace, rows) in changes {
                let index = if namespace == "faces" {
                    owner.ai.faces_index().clone()
                } else {
                    let tier = namespace
                        .parse::<AiTier>()
                        .map_err(|_| anyhow::anyhow!("Unknown vector namespace"))?;
                    owner.ai.vision_index(tier)?
                };
                let mut removed = Vec::new();
                for (slot, payload) in rows {
                    if let Some(bytes) = payload {
                        let vec = decode_centroid_le(&bytes)
                            .ok_or_else(|| anyhow::anyhow!("Malformed vector journal entry"))?;
                        index.add(slot, &vec)?;
                    } else {
                        removed.push(slot);
                    }
                }
                index.mark_deleted_many(removed.iter().copied())?;
                index.sync_data()?;
            }
            Ok(())
        })
        .await??;
        state
            .db
            .write_bookkeeping(move |db| {
                db.execute("DELETE FROM vector_log WHERE seq<=?1", [last])?;
                Ok(())
            })
            .await?;
    }
    // Recompute only the people touched by a replacement or relink. A reader
    // snapshot is cheap when there is nothing to repair.
    let dirty = state
        .db
        .read(|db| {
            Ok(
                db.query_row("SELECT EXISTS(SELECT 1 FROM pending_centroids)", [], |r| {
                    r.get::<_, bool>(0)
                })?,
            )
        })
        .await?;
    if dirty {
        // A large relink or restore may touch thousands of people. Let
        // interactive writes through between batches and leave pending rows
        // intact if a chat starts or the machine switches to Gaming.
        const PAGE: usize = 32;
        while !paused() {
            let monitor = state.clone();
            let idx = state.ai.faces_index().clone();
            let done =
                state
                    .db
                    .write(move |db| {
                        let tx = db.transaction()?;
                        let ids = tx.prepare(
                    "SELECT person_id FROM pending_centroids ORDER BY person_id LIMIT ?1"
                )?.query_map([PAGE as i64], |r| r.get::<_, String>(0))?
                  .collect::<Result<Vec<_>, _>>()?;
                        let now = chrono::Utc::now().timestamp_millis();
                        let mut repaired = 0;
                        for id in &ids {
                            if super::worker::analysis_interrupted(&monitor, epoch) {
                                break;
                            }
                            crate::routes::people::recompute_person_centroid(&tx, &idx, id, now)?;
                            tx.execute("DELETE FROM pending_centroids WHERE person_id=?1", [id])?;
                            repaired += 1;
                        }
                        tx.commit()?;
                        Ok(repaired == ids.len() && repaired < PAGE)
                    })
                    .await?;
            if done {
                break;
            }
            tokio::task::yield_now().await;
        }
    }
    Ok(!paused())
}
