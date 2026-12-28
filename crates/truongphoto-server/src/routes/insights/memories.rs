//! Memories: On this day, trips and days out, year in review.

use crate::error::AppError;
use crate::extractors::RbacContext;
use crate::state::AppState;
use axum::{
    extract::{Query, State},
    Json,
};
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::Arc;
use truongphoto_core::{
    NamedCount, OnThisDayResponse, OnThisDayYear, PersonSummary, RangeAssetsResponse, RbacScope,
    TripSummary, TripsResponse, YearInReviewResponse, YearPerson,
};
use truongphoto_db::repo;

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

fn local_year(local_ms: i64) -> i32 {
    use chrono::Datelike;
    chrono::DateTime::from_timestamp_millis(local_ms).map_or(1970, |d| d.year())
}

fn local_month0(local_ms: i64) -> usize {
    use chrono::Datelike;
    chrono::DateTime::from_timestamp_millis(local_ms).map_or(0, |d| d.month0() as usize)
}

/// The photo to show for a group: the sharpest favourite, else the sharpest, else the middle one.
fn pick_cover(moments: &[repo::insights::TileMoment]) -> Option<&repo::insights::TileMoment> {
    let score = |m: &&repo::insights::TileMoment| {
        (
            u8::from(m.is_favorite),
            u8::from(!m.is_video),
            m.sharpness.unwrap_or(-1.0),
        )
    };
    moments
        .iter()
        .filter(|m| m.sharpness.is_some() || m.is_favorite)
        .max_by(|a, b| {
            score(a)
                .partial_cmp(&score(b))
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .or_else(|| moments.get(moments.len() / 2))
}

fn most_common<'a>(values: impl Iterator<Item = &'a str>) -> Vec<(String, u64)> {
    let mut counts: HashMap<&str, u64> = HashMap::new();
    for v in values {
        *counts.entry(v).or_insert(0) += 1;
    }
    let mut out: Vec<(String, u64)> = counts
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
    out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    out
}

fn draft_trips(moments: &[repo::insights::TileMoment]) -> Vec<TripDraft> {
    repo::insights::detect_events(moments)
        .into_iter()
        .filter_map(|range| {
            let group = &moments[range];
            let first = group.first()?;
            let last = group.last()?;
            let days: std::collections::HashSet<i64> = group
                .iter()
                .map(|m| m.local_ms.div_euclid(MS_PER_DAY))
                .collect();
            let place = most_common(group.iter().filter_map(|m| m.geo_city.as_deref()))
                .into_iter()
                .next()
                .map(|(name, _)| name);
            let title = place
                .or_else(|| {
                    repo::insights::event_folder_title(
                        group.iter().filter_map(|m| m.rel_path.as_deref()),
                    )
                })
                .unwrap_or_else(|| {
                    if days.len() > 1 {
                        "Trip".to_string()
                    } else {
                        "Day out".to_string()
                    }
                });
            Some(TripDraft {
                title,
                start_ms: first.capture_at_ms,
                end_ms: last.capture_at_ms,
                days: days.len() as u32,
                total: group.len() as u64,
                cover_id: pick_cover(group)?.id.clone(),
                start_local_year: local_year(first.local_ms),
            })
        })
        .collect()
}

async fn finish_trips(
    state: &Arc<AppState>,
    scope: RbacScope,
    drafts: Vec<TripDraft>,
) -> Result<Vec<TripSummary>, AppError> {
    let ids: Vec<String> = drafts.iter().map(|d| d.cover_id.clone()).collect();
    let covers = state
        .db
        .read(move |conn| repo::search::load_asset_summaries_by_ids(conn, &scope, &ids))
        .await?;
    let mut trips: Vec<TripSummary> = drafts
        .into_iter()
        .filter_map(|d| {
            covers.get(&d.cover_id).cloned().map(|cover| TripSummary {
                title: d.title,
                start_ms: d.start_ms,
                end_ms: d.end_ms,
                days: d.days,
                total: d.total,
                cover,
            })
        })
        .collect();
    trips.sort_by_key(|row| std::cmp::Reverse(row.start_ms));
    Ok(trips)
}

/// `GET /api/memories/trips` (Authenticated + RbacContext): trips and days out, newest first.
pub async fn list_trips(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
) -> Result<Json<TripsResponse>, AppError> {
    let scope = rbac.scope;
    let memo = &state.resources.insights.trips;
    let key = scope.clone();
    let _building = memo.building.lock().await;
    let generation = state.db.write_generation();
    if let Some(hit) = memo.get(&key, generation) {
        return Ok(Json(hit));
    }
    let epoch = state
        .resources
        .release_epoch
        .load(std::sync::atomic::Ordering::Acquire);
    let scope_load = scope.clone();
    let moments = state
        .db
        .read(move |conn| repo::insights::list_tile_moments(conn, &scope))
        .await?;
    let drafts = tokio::task::spawn_blocking(move || draft_trips(&moments))
        .await
        .map_err(|e| AppError::internal(format!("Trips worker panicked: {e}")))?;
    let trips = finish_trips(&state, scope_load, drafts).await?;
    let response = TripsResponse { trips };
    if response.trips.len() <= 1_000
        && !state.resources.constrained()
        && generation == state.db.write_generation()
        && epoch
            == state
                .resources
                .release_epoch
                .load(std::sync::atomic::Ordering::Acquire)
    {
        memo.put(key, generation, &response);
    }
    Ok(Json(response))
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
    // People and tags in the review come from AI results.
    let memo = &state.resources.insights.year;
    let key = (scope.clone(), q.year);
    let _building = memo.building.lock().await;
    let generation = state.db.any_generation();
    if let Some(hit) = memo.get(&key, generation) {
        return Ok(Json(hit));
    }
    let epoch = state
        .resources
        .release_epoch
        .load(std::sync::atomic::Ordering::Acquire);
    let scope_moments = scope.clone();
    let moments = state
        .db
        .read(move |conn| repo::insights::list_tile_moments(conn, &scope_moments))
        .await?;

    let mut years: Vec<i32> = moments.iter().map(|m| local_year(m.local_ms)).collect();
    years.sort_unstable_by(|a, b| b.cmp(a));
    years.dedup();
    let Some(year) = q.year.or_else(|| years.first().copied()) else {
        return Ok(Json(YearInReviewResponse::default()));
    };

    struct YearStats {
        photos: u64,
        videos: u64,
        months: Vec<u64>,
        cameras: Vec<(String, u64)>,
        places: Vec<(String, u64)>,
        highlight_ids: Vec<String>,
        trip_drafts: Vec<TripDraft>,
    }
    let stats = tokio::task::spawn_blocking(move || {
        let in_year: Vec<repo::insights::TileMoment> = moments
            .iter()
            .filter(|m| local_year(m.local_ms) == year)
            .cloned()
            .collect();
        let mut months = vec![0u64; 12];
        for m in &in_year {
            months[local_month0(m.local_ms)] += 1;
        }
        let videos = in_year.iter().filter(|m| m.is_video).count() as u64;
        let cameras = most_common(in_year.iter().filter_map(|m| m.camera_model.as_deref()));
        let places = most_common(
            in_year
                .iter()
                .filter_map(|m| m.geo_city.as_deref().or(m.geo_country.as_deref())),
        );

        // Highlights: favourites first, then the two sharpest photos of each month.
        let mut highlight_ids: Vec<String> = Vec::new();
        let mut favs: Vec<&repo::insights::TileMoment> =
            in_year.iter().filter(|m| m.is_favorite).collect();
        favs.sort_by(|a, b| {
            b.sharpness
                .unwrap_or(0.0)
                .partial_cmp(&a.sharpness.unwrap_or(0.0))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        highlight_ids.extend(favs.iter().take(MAX_HIGHLIGHTS / 2).map(|m| m.id.clone()));
        for month in 0..12 {
            let mut in_month: Vec<&repo::insights::TileMoment> = in_year
                .iter()
                .filter(|m| !m.is_video && local_month0(m.local_ms) == month)
                .filter(|m| m.sharpness.is_some())
                .collect();
            in_month.sort_by(|a, b| {
                b.sharpness
                    .partial_cmp(&a.sharpness)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            for m in in_month.into_iter().take(2) {
                if highlight_ids.len() < MAX_HIGHLIGHTS && !highlight_ids.contains(&m.id) {
                    highlight_ids.push(m.id.clone());
                }
            }
        }
        let trip_drafts: Vec<TripDraft> = draft_trips(&moments)
            .into_iter()
            .filter(|t| t.start_local_year == year)
            .collect();
        YearStats {
            photos: in_year.len() as u64 - videos,
            videos,
            months,
            cameras,
            places,
            highlight_ids,
            trip_drafts,
        }
    })
    .await
    .map_err(|e| AppError::internal(format!("Year in review worker panicked: {e}")))?;

    let stats_has_photos = stats.photos + stats.videos > 0;
    let scope_people = scope.clone();
    let scope_hl = scope.clone();
    let highlight_ids = stats.highlight_ids.clone();
    let (top_people, highlights) = state
        .db
        .read(move |conn| {
            let mut top_people = Vec::new();
            if stats_has_photos {
                let counts =
                    repo::insights::top_people_in_local_year(conn, &scope_people, year, 8)?;
                let people: HashMap<String, PersonSummary> =
                    repo::people::list_people_filtered(conn, &scope_people, false)?
                        .into_iter()
                        .map(|p| (p.id.clone(), p))
                        .collect();
                for (pid, photos) in counts {
                    if let Some(person) = people.get(&pid) {
                        top_people.push(YearPerson {
                            person: person.clone(),
                            photos,
                        });
                    }
                }
            }
            let mut map =
                repo::search::load_asset_summaries_by_ids(conn, &scope_hl, &highlight_ids)?;
            let mut highlights: Vec<_> = highlight_ids
                .iter()
                .filter_map(|id| map.remove(id))
                .collect();
            highlights.sort_by_key(|row| row.capture_at_ms);
            Ok((top_people, highlights))
        })
        .await?;
    let trips = finish_trips(&state, scope, stats.trip_drafts).await?;
    let named = |v: Vec<(String, u64)>| {
        v.into_iter()
            .take(5)
            .map(|(name, count)| NamedCount { name, count })
            .collect::<Vec<_>>()
    };

    let response = YearInReviewResponse {
        year,
        years,
        photos: stats.photos,
        videos: stats.videos,
        months: stats.months,
        top_people,
        top_cameras: named(stats.cameras),
        top_places: named(stats.places),
        trips,
        highlights,
    };
    if !state.resources.constrained()
        && generation == state.db.any_generation()
        && epoch
            == state
                .resources
                .release_epoch
                .load(std::sync::atomic::Ordering::Acquire)
    {
        memo.put(key, generation, &response);
    }
    Ok(Json(response))
}
