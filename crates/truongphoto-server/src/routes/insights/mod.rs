//! Library insights: people merge suggestions, the duplicate finder, Find similar, memories
//! (On this day, trips, year in review), blurry-photo cleanup and smart albums.

use std::collections::HashMap;
use truongphoto_core::PersonSummary;

mod cleanup;
mod memories;
mod people;
mod similar;
mod smart_albums;

pub(crate) use cleanup::*;
pub(crate) use memories::*;
pub(crate) use people::*;
pub(crate) use similar::*;
pub(crate) use smart_albums::*;

/// Results reused while nothing in the library has been written (and for at most 10 minutes):
/// trips, year in review, duplicates and merge suggestions each scan the whole library.
const MEMO_TTL: std::time::Duration = std::time::Duration::from_secs(600);

type MemoMap<T> = parking_lot::Mutex<HashMap<String, (u64, std::time::Instant, T)>>;

fn memo_get<T: Clone>(memo: &MemoMap<T>, key: &str, generation: u64) -> Option<T> {
    let map = memo.lock();
    let (generation_then, at, value) = map.get(key)?;
    (*generation_then == generation && at.elapsed() < MEMO_TTL).then(|| value.clone())
}

fn memo_put<T>(memo: &MemoMap<T>, key: String, generation: u64, value: T) {
    let mut map = memo.lock();
    if map.len() > 64 {
        map.clear();
    }
    map.insert(key, (generation, std::time::Instant::now(), value));
}

fn cosine(a: &[f32], b: &[f32]) -> f32 {
    let (mut dot, mut na, mut nb) = (0.0f32, 0.0f32, 0.0f32);
    for (x, y) in a.iter().zip(b) {
        dot += x * y;
        na += x * x;
        nb += y * y;
    }
    if na <= 0.0 || nb <= 0.0 {
        0.0
    } else {
        dot / (na.sqrt() * nb.sqrt())
    }
}

/// Which of two people a merge should keep: a named person, otherwise the one with more faces.
fn keep_first(a: &PersonSummary, b: &PersonSummary) -> bool {
    match (a.name.is_some(), b.name.is_some()) {
        (true, false) => true,
        (false, true) => false,
        _ => a.face_count >= b.face_count,
    }
}
