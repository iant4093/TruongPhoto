//! Library insights: people merge suggestions, the duplicate finder, Find similar, memories
//! (On this day, trips, year in review), blurry-photo cleanup and smart albums.

use truongphoto_core::{
    DuplicatesResponse, PersonMergeSuggestionsResponse, PersonSummary, RbacScope,
    YearInReviewResponse,
};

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

// Each server keeps just its most recently used result for each expensive
// report. The visibility scope and query are part of the typed key.
#[derive(Default)]
pub(crate) struct InsightCache {
    duplicates: Memo<RbacScope, DuplicatesResponse>,
    people_order: Memo<RbacScope, std::sync::Arc<truongphoto_db::repo::people::PeopleOrder>>,
    suggestions: Memo<(), PersonMergeSuggestionsResponse>,
    lookalikes: Memo<String, PersonMergeSuggestionsResponse>,
    memories: Memo<RbacScope, std::sync::Arc<memories::MemoryOverview>>,
    year_leaders: Memo<RbacScope, std::sync::Arc<truongphoto_db::repo::insights::YearLeaders>>,
    year: Memo<(RbacScope, Option<i32>), YearInReviewResponse>,
}

impl InsightCache {
    pub(crate) fn people_changed(&self) {
        self.people_order.expire(true);
        self.year_leaders.expire(true);
        self.year.expire(true);
        self.suggestions.expire(true);
        self.lookalikes.expire(true);
    }

    pub(crate) fn expire(&self, force: bool) {
        self.duplicates.expire(force);
        self.people_order.expire(force);
        self.suggestions.expire(force);
        self.lookalikes.expire(force);
        self.memories.expire(force);
        self.year_leaders.expire(force);
        self.year.expire(force);
    }
}

const MEMO_TTL: std::time::Duration = std::time::Duration::from_secs(600);

struct Entry<K, T> {
    key: K,
    generation: u64,
    at: std::time::Instant,
    value: T,
}

struct Memo<K, T> {
    entry: parking_lot::Mutex<Option<Entry<K, T>>>,
    // A second visit while the first is loading can reuse its finished result.
    building: tokio::sync::Mutex<()>,
}

impl<K, T> Default for Memo<K, T> {
    fn default() -> Self {
        Self {
            entry: parking_lot::Mutex::new(None),
            building: tokio::sync::Mutex::new(()),
        }
    }
}

impl<K: PartialEq, T: Clone> Memo<K, T> {
    fn get(&self, key: &K, generation: u64) -> Option<T> {
        self.project(key, generation, Clone::clone)
    }

    fn project<R>(&self, key: &K, generation: u64, extract: impl FnOnce(&T) -> R) -> Option<R> {
        let held = self.entry.lock();
        let entry = held.as_ref()?;
        (entry.generation == generation && entry.key == *key && entry.at.elapsed() < MEMO_TTL)
            .then(|| extract(&entry.value))
    }

    fn put(&self, key: K, generation: u64, value: &T) {
        let entry = Entry {
            key,
            generation,
            at: std::time::Instant::now(),
            value: value.clone(),
        };
        let previous = self.entry.lock().replace(entry);
        drop(previous);
    }

    fn expire(&self, force: bool) {
        let mut held = self.entry.lock();
        if force || held.as_ref().is_some_and(|e| e.at.elapsed() >= MEMO_TTL) {
            let old = held.take();
            drop(held);
            drop(old);
        }
    }
}

/// Prefer a user-chosen profile even when an unnamed group has more photos.
fn keep_first(a: &PersonSummary, b: &PersonSummary) -> bool {
    let priority = |p: &PersonSummary| {
        let named = p.name.as_deref().is_some_and(|n| !n.trim().is_empty());
        (named, p.is_pinned, p.face_count)
    };
    priority(a) >= priority(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changes_to_people_drop_both_yearly_rankings_and_the_selected_review() {
        let cache = InsightCache::default();
        let admin = RbacScope::AdminAll;
        let key = (admin.clone(), None);
        cache
            .year
            .put(key.clone(), 1, &YearInReviewResponse::default());
        cache
            .year_leaders
            .put(admin.clone(), 1, &std::sync::Arc::default());
        assert!(cache.year_leaders.get(&admin, 1).is_some());
        assert!(cache
            .year_leaders
            .get(&RbacScope::RestrictedFolders(vec![]), 1)
            .is_none());
        cache.people_changed();
        assert!(cache.year.get(&key, 1).is_none());
        assert!(cache.year_leaders.get(&admin, 1).is_none());
    }

    #[test]
    fn report_cache_is_scoped_to_one_request_one_revision_and_one_server() {
        let local = InsightCache::default();
        let other = InsightCache::default();
        let key = (RbacScope::AdminAll, Some(2023));
        local
            .year
            .put(key.clone(), 1, &YearInReviewResponse::default());
        assert!(local.year.get(&key, 1).is_some());
        assert!(other.year.get(&key, 1).is_none());
        assert!(local.year.get(&key, 2).is_none());
        assert!(local
            .year
            .get(&(RbacScope::RestrictedFolders(vec![]), Some(2023)), 1)
            .is_none());
        let next = (RbacScope::AdminAll, None);
        local
            .year
            .put(next.clone(), 1, &YearInReviewResponse::default());
        assert!(local.year.get(&key, 1).is_none());
        local.expire(false);
        assert!(local.year.get(&next, 1).is_some());
        local.expire(true);
        assert!(local.year.get(&next, 1).is_none());
    }
}
