//! Independent evidence for People placement, recognition and review.
use rusqlite::{
    functions::{Aggregate, Context, FunctionFlags},
    Connection, Result, Row,
};
use std::collections::HashMap;

// Each camera gets its own sequence. Consecutive frames closer than this
// belong to the same burst even if the best frames are much farther apart.
const BURST_GAP_MS: u64 = 3_000;

/// Join by the primary file id before gathering evidence. Checking its
/// asset id keeps incomplete entries on the per-asset fallback.
pub const FACE_SOURCE_JOINS: &str = "
    LEFT JOIN asset_files af ON af.id=a.primary_file_id AND af.asset_id=a.id AND af.folder_id=a.folder_id
    LEFT JOIN deterministic_photo_meta meta ON meta.asset_id=a.id";

/// Keep the primary file, any paired still and the logical stack as
/// independent links. A loose copy can match either part of a camera pair.
/// Only paired photos need the extra indexed lookup. The saved companion
/// remains the source of its face detections even if temporarily missing.
/// A partial fingerprint can only discount evidence, never assign a face,
/// merge photos or remove a file.
pub const FACE_SOURCE_SQL: &str = "COALESCE(
    CASE WHEN af.file_size>0 AND length(af.partial_blake3)=64
         THEN 'copy:' || af.partial_blake3 END, a.id),
    a.stack_group_id,a.capture_at_ms,meta.camera_model,
    CASE WHEN a.kind='raw_jpg_stack' THEN (
        SELECT 'copy:' || companion.partial_blake3
        FROM asset_files companion INDEXED BY idx_asset_files_asset
        WHERE companion.asset_id=a.id AND companion.folder_id=a.folder_id
          AND companion.file_role='jpeg_companion' AND companion.file_size>0
          AND length(companion.partial_blake3)=64 LIMIT 1
    ) END";

#[derive(Debug)]
pub struct FaceSighting {
    pub file: Box<str>,
    pub companion: Option<Box<str>>,
    pub stack: Option<Box<str>>,
    pub captured: i64,
    pub camera: Option<Box<str>>,
}

impl FaceSighting {
    pub fn from_row(row: &Row<'_>, start: usize) -> Result<Self> {
        Ok(Self {
            file: row.get(start)?,
            stack: row.get(start + 1)?,
            captured: row.get(start + 2)?,
            camera: row.get(start + 3)?,
            companion: row.get(start + 4)?,
        })
    }
}

#[derive(Clone, Copy)]
struct Group<'a> {
    best: usize,
    time: i64,
    camera: Option<&'a str>,
}

fn root(groups: &mut [Group<'_>], mut i: usize) -> usize {
    while groups[i].best != i {
        groups[i].best = groups[groups[i].best].best;
        i = groups[i].best;
    }
    i
}

/// Rows are ranked by preference, usually manual choices then quality. A
/// late row can bridge two earlier groups through a stack and a fingerprint.
/// Resolve all connections before choosing a representative or a burst.
pub fn independent_sightings<'a>(ranked: impl Iterator<Item = &'a FaceSighting>) -> Vec<usize> {
    let mut groups = Vec::with_capacity(ranked.size_hint().0);
    let mut files = HashMap::new();
    let mut stacks = HashMap::new();
    for (rank, row) in ranked.enumerate() {
        let file = *files.entry(row.file.as_ref()).or_insert(rank);
        let companion = row
            .companion
            .as_deref()
            .map(|key| *files.entry(key).or_insert(rank));
        let stack = row
            .stack
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|key| *stacks.entry(key).or_insert(rank))
            .unwrap_or(rank);
        groups.push(Group {
            best: rank,
            time: row.captured,
            camera: row
                .camera
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty()),
        });
        // Link every prior representative, including when this pair is
        // ranked below loose copies of both originals in separate stacks.
        let mut best = rank;
        for link in [Some(file), companion, Some(stack)].into_iter().flatten() {
            let other = root(&mut groups, link);
            groups[best.max(other)].best = best.min(other);
            best = best.min(other);
        }
        groups[rank].best = best;
    }
    drop(files);
    drop(stacks);
    // The earliest timestamp is independent of the ranking. If two cameras
    // disagree, do not let the group absorb an unrelated shot from either.
    for i in 0..groups.len() {
        let best = root(&mut groups, i);
        if best == i {
            continue;
        }
        let row = groups[i];
        let group = &mut groups[best];
        group.time = group.time.min(row.time);
        if let Some(model) = row.camera {
            match group.camera {
                None => group.camera = Some(model),
                Some(existing) if model != existing => group.camera = Some(""),
                _ => {}
            }
        }
    }

    let mut selected = Vec::new();
    let mut bursts = Vec::new();
    for (rank, group) in groups.into_iter().enumerate() {
        if rank != group.best {
            continue;
        }
        match group.camera {
            Some(model) if !model.is_empty() => bursts.push((model, group.time, rank)),
            _ => selected.push(rank),
        }
    }
    bursts.sort_unstable();
    let mut previous = None;
    for (camera, time, rank) in bursts {
        if let Some((model, last, position)) = previous {
            if camera == model && time.abs_diff(last) < BURST_GAP_MS {
                selected[position] = rank.min(selected[position]);
                previous = Some((camera, time, position));
                continue;
            }
        }
        previous = Some((camera, time, selected.len()));
        selected.push(rank);
    }
    selected.sort_unstable();
    selected
}

// Used only in a correlated subquery, so the rows for at most one unnamed
// profile are held at a time. Only the folder-scoped rows reach the counter.
struct Counter;

impl Aggregate<Vec<FaceSighting>, i64> for Counter {
    fn init(&self, _: &mut Context<'_>) -> Result<Vec<FaceSighting>> {
        Ok(Vec::new())
    }

    fn step(&self, ctx: &mut Context<'_>, rows: &mut Vec<FaceSighting>) -> Result<()> {
        rows.push(FaceSighting {
            file: ctx.get(0)?,
            stack: ctx.get(1)?,
            captured: ctx.get(2)?,
            camera: ctx.get(3)?,
            companion: ctx.get(4)?,
        });
        Ok(())
    }

    fn finalize(&self, _: &mut Context<'_>, rows: Option<Vec<FaceSighting>>) -> Result<i64> {
        let rows = rows.unwrap_or_default();
        Ok(independent_sightings(rows.iter()).len() as i64)
    }
}

pub(super) fn ensure_counter(db: &Connection) -> Result<()> {
    // Installing a function a second time can invalidate other live statements.
    let installed: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_function_list WHERE name='tp_appearances' AND narg=5)",
        [],
        |row| row.get(0),
    )?;
    if !installed {
        db.create_aggregate_function(
            "tp_appearances",
            5,
            FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DIRECTONLY,
            Counter,
        )?;
    }
    Ok(())
}

#[test]
fn ranking_selects_the_winner_without_changing_the_camera_or_burst() {
    let mut rows = [
        ("f1", Some("s"), 8_000, Some(" Phone  ")),
        ("f2", None, 2_999, Some("Phone")),
        ("f3", Some("s"), 0, None),
        ("f4", None, 5_999, Some("Phone")),
        ("f5", None, 2_999, None),
    ]
    .map(|(file, stack, captured, camera)| FaceSighting {
        file: file.into(),
        companion: None,
        stack: stack.map(Into::into),
        captured,
        camera: camera.map(Into::into),
    });
    assert_eq!(independent_sightings(rows.iter()), [0, 3, 4]);
    assert_eq!(independent_sightings(rows.iter().rev()), [0, 1, 2]);
    rows[2].camera = Some("Other".into());
    assert_eq!(independent_sightings(rows.iter()), [0, 1, 3, 4]);
    assert_eq!(independent_sightings(rows.iter().rev()), [0, 1, 2, 3]);
}
