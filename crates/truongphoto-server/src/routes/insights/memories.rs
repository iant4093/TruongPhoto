//! Memories: On this day, trips and days out, year in review.

use crate::error::AppError;
use crate::extractors::RbacContext;
use crate::state::AppState;
use axum::{
    extract::{Query, State},
    Json,
};
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{atomic::Ordering, Arc};
use truongphoto_core::{
    NamedCount, OnThisDayResponse, OnThisDayYear, RangeAssetsResponse, RbacScope, TripSummary,
    TripsResponse, YearInReviewResponse, YearPerson,
};
use truongphoto_db::{repo, repo::insights::TileMoment, rusqlite::Connection, DbResult};

const MAX_ON_THIS_DAY_ITEMS_PER_YEAR: usize = 60;

/// Query string for `GET /api/memories/on-this-day` (the viewer's local date).
#[derive(Debug, Deserialize)]
pub struct OnThisDayQuery {
    pub year: i32,
    pub month: u32,
    pub day: u32,
}

/// `GET /api/memories/on-this-day?year&month&day` (Authenticated + RbacContext).
pub async fn on_this_day(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    axum::extract::RawQuery(raw_query): axum::extract::RawQuery,
    Query(q): Query<OnThisDayQuery>,
) -> Result<axum::response::Response, AppError> {
    if !(1..=12).contains(&q.month) || !(1..=31).contains(&q.day) {
        return Err(AppError::validation("month must be 1-12 and day 1-31."));
    }
    let etag = crate::routes::etag::library_etag(
        &rbac,
        "on_this_day",
        raw_query.as_deref().unwrap_or(""),
        state.db.write_generation(),
    );
    if crate::routes::etag::is_fresh(&headers, &etag) {
        return Ok(crate::routes::etag::not_modified(&etag));
    }
    let scope = rbac.scope;
    let (year, month, day) = (q.year, q.month, q.day);
    let rows = state
        .db
        .read(move |conn| repo::insights::list_on_this_day(conn, &scope, month, day, year))
        .await?;

    let mut years: Vec<OnThisDayYear> = Vec::new();
    for (photo_year, summary) in rows {
        if years.last().map(|y| y.year) != Some(photo_year) {
            years.push(OnThisDayYear {
                year: photo_year,
                years_ago: year - photo_year,
                total: 0,
                items: Vec::new(),
            });
        }
        if let Some(entry) = years.last_mut() {
            entry.total += 1;
            if entry.items.len() < MAX_ON_THIS_DAY_ITEMS_PER_YEAR {
                entry.items.push(summary);
            }
        }
    }
    years.sort_by_key(|row| std::cmp::Reverse(row.year));
    // Rows are ordered by capture time, so a year could appear twice only if local and UTC
    // years disagree around midnight; merge such neighbours.
    years.dedup_by(|later, earlier| {
        if later.year == earlier.year {
            earlier.total += later.total;
            earlier.items.append(&mut later.items);
            earlier.items.truncate(MAX_ON_THIS_DAY_ITEMS_PER_YEAR);
            true
        } else {
            false
        }
    });

    Ok(crate::routes::etag::tagged_json(
        OnThisDayResponse { month, day, years },
        &etag,
    ))
}

const MS_PER_DAY: i64 = 86_400_000;

const MAX_RANGE_ITEMS: usize = 20_000;

const MAX_HIGHLIGHTS: usize = 24;

/// A detected trip before its cover summary is loaded.
struct TripDraft {
    title: String,
    start_ms: i64,
    end_ms: i64,
    days: u32,
    total: u64,
    cover_id: String,
    start_local_year: i32,
}

type Counts = HashMap<String, u64>;

fn count(counts: &mut Counts, value: &str) {
    if let Some(n) = counts.get_mut(value) {
        *n += 1;
    } else {
        counts.insert(value.to_owned(), 1);
    }
}

fn ranked(counts: Counts, limit: usize) -> Vec<NamedCount> {
    let mut values: Vec<_> = counts.into_iter().collect();
    values.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    values
        .into_iter()
        .take(limit)
        .map(|(name, count)| NamedCount { name, count })
        .collect()
}

#[derive(Default)]
struct YearBuilder {
    months: [u64; 12],
    videos: u64,
    cameras: Counts,
    places: Counts,
    favourites: Vec<(f32, String)>,
    sharpest: [Vec<(f32, String)>; 12],
}

#[derive(Default, Clone)]
struct YearStats {
    months: [u64; 12],
    videos: u64,
    cameras: Vec<NamedCount>,
    places: Vec<NamedCount>,
    highlights: Vec<String>,
}

fn keep_sharpest(best: &mut Vec<(f32, String)>, m: &TileMoment, limit: usize) {
    let score = m.sharpness.unwrap_or_default();
    // Ties keep the earlier capture, just like the stable sort on the timeline.
    let at = best.partition_point(|(s, _)| *s >= score);
    if at < limit {
        best.insert(at, (score, m.id.clone()));
        best.truncate(limit);
    }
}

impl YearBuilder {
    fn add(&mut self, month: usize, m: &TileMoment) {
        self.months[month] += 1;
        self.videos += u64::from(m.is_video);
        if let Some(camera) = m.camera_model.as_deref() {
            count(&mut self.cameras, camera);
        }
        if let Some(place) = m.geo_city.as_deref().or(m.geo_country.as_deref()) {
            count(&mut self.places, place);
        }
        if m.is_favorite {
            keep_sharpest(&mut self.favourites, m, MAX_HIGHLIGHTS / 2);
        }
        if !m.is_video && m.sharpness.is_some() {
            keep_sharpest(&mut self.sharpest[month], m, 2);
        }
    }

    fn finish(self) -> YearStats {
        let mut highlights: Vec<_> = self.favourites.into_iter().map(|(_, id)| id).collect();
        for (_, id) in self.sharpest.into_iter().flatten() {
            if highlights.len() == MAX_HIGHLIGHTS {
                break;
            }
            if !highlights.contains(&id) {
                highlights.push(id);
            }
        }
        YearStats {
            months: self.months,
            videos: self.videos,
            cameras: ranked(self.cameras, 5),
            places: ranked(self.places, 5),
            highlights,
        }
    }
}

/// One open event. Keep only IDs for the midpoint fallback until a scored
/// or favourite cover appears. Long trips do not retain all photo metadata.
#[derive(Default)]
struct Event {
    year: i32,
    start: i64,
    end: i64,
    total: usize,
    days: HashSet<i64>,
    cities: Counts,
    folders: Counts,
    cover: Option<((bool, bool, f32), String)>,
    fallback: Vec<String>,
}

impl Event {
    fn add(&mut self, year: i32, m: TileMoment) {
        if self.total == 0 {
            self.year = year;
            self.start = m.capture_at_ms;
        }
        self.end = m.capture_at_ms;
        self.total += 1;
        self.days.insert(m.local_ms.div_euclid(MS_PER_DAY));
        if let Some(city) = m.geo_city.as_deref() {
            count(&mut self.cities, city);
        } else if self.cities.is_empty() {
            if let Some(name) = m.rel_path.as_deref().and_then(repo::insights::event_folder) {
                count(&mut self.folders, name);
            }
        }
        if m.sharpness.is_some() || m.is_favorite {
            let score = (m.is_favorite, !m.is_video, m.sharpness.unwrap_or(-1.0));
            // On equal scores the last frame was the original trip cover.
            if self.cover.as_ref().is_none_or(|(best, _)| score >= *best) {
                self.cover = Some((score, m.id));
                self.fallback = Vec::new();
            }
        } else if self.cover.is_none() {
            self.fallback.push(m.id);
        }
    }

    fn finish(mut self) -> Option<TripDraft> {
        if self.total < repo::insights::EVENT_MIN_PHOTOS {
            return None;
        }
        let days = self.days.len() as u32;
        let title = ranked(self.cities, 1)
            .into_iter()
            .next()
            .map(|x| x.name)
            .or_else(|| {
                ranked(self.folders, 1)
                    .into_iter()
                    .next()
                    .map(|x| x.name.trim().to_owned())
            })
            .unwrap_or_else(|| {
                if days > 1 {
                    "Trip".into()
                } else {
                    "Day out".into()
                }
            });
        let cover_id = match self.cover {
            Some((_, id)) => id,
            None => self.fallback.swap_remove(self.total / 2),
        };
        Some(TripDraft {
            title,
            start_ms: self.start,
            end_ms: self.end,
            days,
            total: self.total as u64,
            cover_id,
            start_local_year: self.year,
        })
    }
}

#[derive(Default)]
struct OverviewBuilder {
    years: BTreeMap<i32, YearBuilder>,
    trips: Vec<TripDraft>,
    current: Event,
}

impl OverviewBuilder {
    fn add(&mut self, m: TileMoment) {
        use chrono::Datelike;
        let (year, month) = chrono::DateTime::from_timestamp_millis(m.local_ms)
            .map_or((1970, 0), |d| (d.year(), d.month0() as usize));
        self.years.entry(year).or_default().add(month, &m);
        if m.capture_at_ms.saturating_sub(self.current.end) > repo::insights::EVENT_GAP_MS {
            self.close_event();
        }
        self.current.add(year, m);
    }

    fn close_event(&mut self) {
        if let Some(trip) = std::mem::take(&mut self.current).finish() {
            self.trips.push(trip);
        }
    }
}

pub(super) struct MemoryOverview {
    years: BTreeMap<i32, YearStats>,
    trips: Vec<(i32, TripSummary)>,
}

impl MemoryOverview {
    fn load(conn: &Connection, scope: &RbacScope) -> DbResult<Self> {
        let mut builder = OverviewBuilder::default();
        repo::insights::visit_tile_moments(conn, scope, |m| builder.add(m))?;
        builder.close_event();
        let ids: Vec<_> = builder.trips.iter().map(|d| d.cover_id.clone()).collect();
        let mut covers = repo::search::load_asset_summaries_by_ids(conn, scope, &ids)?;
        let trips = builder
            .trips
            .into_iter()
            .rev()
            .filter_map(|d| {
                let cover = covers.remove(&d.cover_id)?;
                Some((
                    d.start_local_year,
                    TripSummary {
                        title: d.title,
                        start_ms: d.start_ms,
                        end_ms: d.end_ms,
                        days: d.days,
                        total: d.total,
                        cover,
                    },
                ))
            })
            .collect();
        let years = builder
            .years
            .into_iter()
            .map(|(y, b)| (y, b.finish()))
            .collect();
        Ok(Self { years, trips })
    }

    fn cacheable(&self) -> bool {
        self.trips.len() <= 1_000 && self.years.len() <= 256
    }
}

/// Trips and year summaries share a single scan. Face counts change independently
/// during indexing, so rebuilding them never needs another pass over the timeline.
async fn cached_report<T: Send + Sync + 'static>(
    state: &AppState,
    scope: &RbacScope,
    memo: &super::Memo<RbacScope, Arc<T>>,
    revision: impl Fn() -> u64,
    build: impl FnOnce(&Connection, &RbacScope) -> DbResult<T> + Send + 'static,
    cacheable: impl FnOnce(&T) -> bool,
) -> Result<Arc<T>, AppError> {
    let _building = memo.building.lock().await;
    let generation = revision();
    if let Some(value) = memo.get(scope, generation) {
        return Ok(value);
    }
    let epoch = state.resources.release_epoch.load(Ordering::Acquire);
    let db_scope = scope.clone();
    let report = state
        .db
        .read(move |conn| build(conn, &db_scope).map(Arc::new))
        .await?;
    if cacheable(&report)
        && !state.resources.constrained()
        && generation == revision()
        && epoch == state.resources.release_epoch.load(Ordering::Acquire)
    {
        memo.put(scope.clone(), generation, &report);
    }
    Ok(report)
}

async fn overview(state: &AppState, scope: &RbacScope) -> Result<Arc<MemoryOverview>, AppError> {
    cached_report(
        state,
        scope,
        &state.resources.insights.memories,
        || state.db.memory_generation(),
        MemoryOverview::load,
        MemoryOverview::cacheable,
    )
    .await
}

async fn leaders(
    state: &AppState,
    scope: &RbacScope,
) -> Result<Arc<repo::insights::YearLeaders>, AppError> {
    cached_report(
        state,
        scope,
        &state.resources.insights.year_leaders,
        || state.db.people_generation(),
        |conn, s| repo::insights::people_by_local_year(conn, s, 8),
        |counts| counts.len() <= 256,
    )
    .await
}

/// `GET /api/memories/trips` (Authenticated + RbacContext): trips and days out, newest first.
pub async fn list_trips(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
) -> Result<Json<TripsResponse>, AppError> {
    let data = overview(&state, &rbac.scope).await?;
    let trips = data.trips.iter().map(|(_, trip)| trip.clone()).collect();
    Ok(Json(TripsResponse { trips }))
}

/// Query string for `GET /api/memories/range`.
#[derive(Debug, Deserialize)]
pub struct RangeQuery {
    pub start_ms: i64,
    pub end_ms: i64,
}

/// `GET /api/memories/range?start_ms&end_ms` (Authenticated + RbacContext): a trip's photos.
pub async fn list_range(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    Query(q): Query<RangeQuery>,
) -> Result<Json<RangeAssetsResponse>, AppError> {
    if q.end_ms < q.start_ms {
        return Err(AppError::validation("end_ms must not be before start_ms."));
    }
    let scope = rbac.scope;
    let mut items = state
        .db
        .read(move |conn| {
            repo::insights::list_tiles_in_range(
                conn,
                &scope,
                q.start_ms,
                q.end_ms,
                MAX_RANGE_ITEMS + 1,
            )
        })
        .await?;
    let truncated = items.len() > MAX_RANGE_ITEMS;
    items.truncate(MAX_RANGE_ITEMS);
    Ok(Json(RangeAssetsResponse { items, truncated }))
}

/// Query string for `GET /api/memories/year-in-review`.
#[derive(Debug, Deserialize, Default)]
pub struct YearQuery {
    pub year: Option<i32>,
}

/// `GET /api/memories/year-in-review?year` (Authenticated + RbacContext). Defaults to the most
/// recent year with photos.
pub async fn year_in_review(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    Query(q): Query<YearQuery>,
) -> Result<Json<YearInReviewResponse>, AppError> {
    let scope = rbac.scope;
    // The finished review combines a timeline snapshot with current face assignments.
    let memo = &state.resources.insights.year;
    let key = (scope.clone(), q.year);
    let _building = memo.building.lock().await;
    let generation = state.db.any_generation();
    if let Some(hit) = memo.get(&key, generation) {
        return Ok(Json(hit));
    }
    let epoch = state.resources.release_epoch.load(Ordering::Acquire);
    let (data, counts) = tokio::try_join!(overview(&state, &scope), leaders(&state, &scope))?;
    let years: Vec<_> = data.years.keys().rev().copied().collect();
    let Some(year) = q.year.or_else(|| years.first().copied()) else {
        return Ok(Json(YearInReviewResponse::default()));
    };
    let stats = data.years.get(&year).cloned().unwrap_or_default();
    let trips = data
        .trips
        .iter()
        .filter(|(y, _)| *y == year)
        .map(|(_, trip)| trip.clone())
        .collect();
    let counts = counts.get(&year).cloned().unwrap_or_default();
    let (top_people, highlights) = state
        .db
        .read(move |conn| {
            let ids: Vec<_> = counts.iter().map(|(id, _)| id.clone()).collect();
            let mut people: HashMap<_, _> =
                repo::people::summaries_by_id(conn, &scope, &ids, false)?
                    .into_iter()
                    .map(|p| (p.id.clone(), p))
                    .collect();
            let top_people = counts
                .into_iter()
                .filter_map(|(id, photos)| {
                    people
                        .remove(&id)
                        .map(|person| YearPerson { person, photos })
                })
                .collect();
            let mut map =
                repo::search::load_asset_summaries_by_ids(conn, &scope, &stats.highlights)?;
            let mut highlights: Vec<_> = stats
                .highlights
                .iter()
                .filter_map(|id| map.remove(id))
                .collect();
            highlights.sort_by_key(|row| row.capture_at_ms);
            Ok((top_people, highlights))
        })
        .await?;

    let response = YearInReviewResponse {
        year,
        years,
        photos: stats.months.iter().sum::<u64>() - stats.videos,
        videos: stats.videos,
        months: stats.months.to_vec(),
        top_people,
        top_cameras: stats.cameras,
        top_places: stats.places,
        trips,
        highlights,
    };
    if data.cacheable()
        && !state.resources.constrained()
        && generation == state.db.any_generation()
        && epoch == state.resources.release_epoch.load(Ordering::Acquire)
    {
        memo.put(key, generation, &response);
    }
    Ok(Json(response))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn moment(i: i64, ms: i64) -> TileMoment {
        TileMoment {
            id: i.to_string(),
            capture_at_ms: ms,
            local_ms: ms,
            rel_path: None,
            is_video: false,
            is_favorite: false,
            sharpness: None,
            camera_model: None,
            geo_city: None,
            geo_country: None,
        }
    }

    #[test]
    fn highlights_preserve_favourites_and_earliest_monthly_ties_without_duplicates() {
        let mut year = YearBuilder::default();
        for i in 0..5 {
            let mut m = moment(i, i);
            m.sharpness = (i != 4).then_some(if i == 3 { 0.99 } else { 0.5 });
            m.is_video = i == 3;
            m.is_favorite = i == 1 || i == 4;
            year.add(0, &m);
        }
        let stats = year.finish();
        assert_eq!(stats.videos, 1);
        assert_eq!(stats.months[0], 5);
        assert_eq!(stats.highlights, ["1", "4", "0"]);

        let mut year = YearBuilder::default();
        for i in 0..240 {
            let mut m = moment(i, i);
            m.sharpness = Some(i as f32);
            m.is_favorite = true;
            year.add(i as usize / 20, &m);
        }
        assert_eq!(year.favourites.len(), 12);
        let stats = year.finish();
        assert_eq!(stats.highlights.len(), 24);
        assert_eq!(stats.highlights[0], "239");
        assert_eq!(stats.highlights[12], "19");
    }

    #[test]
    fn events_span_local_midnight_and_end_only_after_a_long_break() {
        let mut builder = OverviewBuilder::default();
        let hour = 3_600_000;
        for i in 0..40 {
            let mut m = moment(i, (i - 15) * hour);
            m.rel_path = Some("Prague/Day 1/JPEG/x.jpg".into());
            builder.add(m);
        }
        // An exact 30 h break still belongs to this trip.
        builder.add(moment(40, 54 * hour));
        for i in 0..29 {
            builder.add(moment(i + 41, 100 * hour + i));
        }
        builder.close_event();
        assert_eq!(builder.years[&1969].months[11], 15);
        assert_eq!(builder.years[&1970].months[0], 55);
        assert_eq!(builder.trips.len(), 1);
        let trip = &builder.trips[0];
        assert_eq!(
            (trip.start_local_year, trip.days, trip.total),
            (1969, 4, 41)
        );
        assert_eq!(trip.title, "Prague");
        assert_eq!(trip.cover_id, "20");
    }

    #[test]
    fn last_sharp_favourite_wins_and_city_counts_use_alphabetical_ties() {
        let mut builder = OverviewBuilder::default();
        for i in 0..30 {
            let mut m = moment(i, i);
            m.geo_city = Some(if i % 2 == 0 { "Rome" } else { "Lisbon" }.to_string());
            m.is_favorite = (1..=3).contains(&i);
            m.is_video = i == 3;
            m.sharpness = Some(if m.is_favorite { 0.4 } else { 0.8 });
            builder.add(m);
        }
        builder.close_event();
        let trip = &builder.trips[0];
        assert_eq!(trip.cover_id, "2");
        assert_eq!(trip.title, "Lisbon");
    }
}
