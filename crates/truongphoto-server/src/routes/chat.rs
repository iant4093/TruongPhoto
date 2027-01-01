use crate::ai::resources::{Policy, KEY};
use crate::error::{ApiJson, AppError};
use crate::extractors::RequireAdmin;
use crate::extractors::{AuthSession, RbacContext};
use crate::ingest::cache_mgr::safe_join_relative;
use crate::routes::search::execute_hybrid_search;
use crate::state::AppState;
use axum::extract::Query;
use axum::{
    extract::{Path as AxumPath, State},
    http::StatusCode,
    Json,
};
use chrono::Utc;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;
use truongphoto_ai::{ChatTurnInput, LibraryChatContext, RerankCandidate};
use truongphoto_core::{
    ChatHitRef, ChatMessageView, ChatRole, ChatSessionDetail, ChatSessionSummary, ChatTier,
    CreateChatSessionRequest, RouterPlan, SearchHit, SearchMode, SearchRequest,
    SendChatMessageRequest, SendChatMessageResponse,
};
use truongphoto_db::{
    repo,
    repo::people::{person_lookup_key, NamedPerson},
    repo::search::{CalendarPeriod, ChatDetail, ChatMedia, PeakPeriod},
    DbError,
};

/// One recent overview per host. A library change or a different folder
/// scope invalidates it, while sending another chat message leaves it usable.
pub(crate) struct CachedSummary {
    at: Instant,
    generation: u64,
    scope: truongphoto_core::RbacScope,
    detail: ChatDetail,
    value: repo::search::LibraryChatSummary,
}

impl CachedSummary {
    fn matches(&self, generation: u64, scope: &truongphoto_core::RbacScope) -> bool {
        self.generation == generation && &self.scope == scope && !self.expired()
    }

    fn load(
        host: &AppState,
        conn: &truongphoto_db::rusqlite::Connection,
        generation: u64,
        scope: &truongphoto_core::RbacScope,
        detail: ChatDetail,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> truongphoto_db::DbResult<repo::search::LibraryChatSummary> {
        // Do not hold the cache lock while reading the library.
        let cached = host
            .resources
            .chat_summary
            .lock()
            .as_ref()
            .filter(|m| m.matches(generation, scope))
            .map(|m| (m.detail, m.value.clone()));
        let summary = match cached {
            Some((level, value)) if level >= detail => return Ok(value),
            prior => repo::search::load_chat_details(conn, scope, detail, prior)?,
        };
        let mut memo = host.resources.chat_summary.lock();
        // A concurrent, more complete answer can finish during this read.
        let covered = memo
            .as_ref()
            .is_some_and(|m| m.matches(generation, scope) && m.detail >= detail);
        if !covered && !cancel.is_cancelled() && generation == host.db.any_generation() {
            *memo = Some(Self {
                at: Instant::now(),
                generation,
                scope: scope.clone(),
                detail,
                value: summary.clone(),
            });
        }
        Ok(summary)
    }

    pub(crate) fn expired(&self) -> bool {
        self.at.elapsed().as_secs() >= 300
    }
}

const DEFAULT_CHAT_LIMIT: usize = 60;
const MAX_CHAT_LIMIT: usize = 500;
const CHAT_PREVIEW_HITS: usize = 8;
const MAX_VLM_RERANK_CANDIDATES: usize = 10;
const RECENT_TURNS_WINDOW: usize = 6;
const UNMATCHED_PERSON_SENTINEL: &str = "__unmatched_person__";

fn levenshtein_ascii_ci(a: &str, b: &str) -> usize {
    let a_bytes: Vec<u8> = a.bytes().map(|c| c.to_ascii_lowercase()).collect();
    let b_bytes: Vec<u8> = b.bytes().map(|c| c.to_ascii_lowercase()).collect();
    if a_bytes.is_empty() {
        return b_bytes.len();
    }
    if b_bytes.is_empty() {
        return a_bytes.len();
    }
    let mut prev: Vec<usize> = (0..=b_bytes.len()).collect();
    let mut curr = vec![0usize; b_bytes.len() + 1];
    for (i, &ac) in a_bytes.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &bc) in b_bytes.iter().enumerate() {
            let cost = usize::from(ac != bc);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b_bytes.len()]
}

#[derive(Debug, Serialize)]
pub struct ChatSessionListResponse {
    pub items: Vec<ChatSessionSummary>,
    pub has_older: bool,
}

#[derive(serde::Deserialize)]
pub struct SessionCursor {
    before_ms: Option<i64>,
    before_id: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct CreateChatSessionResponse {
    pub session: ChatSessionSummary,
}

#[derive(Debug, Serialize)]
pub struct ChatSessionDetailResponse {
    pub has_older: bool,
    pub more_hits: Vec<String>,
    pub session: ChatSessionDetail,
    pub messages: Vec<ChatMessageView>,
}

fn auto_title_from_prompt(prompt: &str) -> String {
    let collapsed: String = prompt.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = collapsed.chars();
    let prefix: String = chars.by_ref().take(48).collect();
    if chars.next().is_some() {
        format!("{prefix}...")
    } else if prefix.is_empty() {
        "New Chat".to_string()
    } else {
        prefix
    }
}

struct ResolvedPeopleOutcome {
    person_ids: Option<Vec<String>>,
    unmatched: Vec<String>,
    ambiguous: Vec<(String, Vec<String>)>,
}

type Choices = std::collections::BTreeMap<String, String>;

#[test]
fn equivalent_name_spellings_leave_both_matches_for_the_user() {
    let people = [
        NamedPerson {
            id: "first".into(),
            name: "Đức Anh".into(),
        },
        NamedPerson {
            id: "second".into(),
            name: "ĐU\u{031B}\u{0301}C  ANH".into(),
        },
        NamedPerson {
            id: "third".into(),
            name: "Đuc Anh".into(),
        },
    ];
    let matches = candidates("Đức Anh", &people);
    assert_eq!(
        matches
            .into_iter()
            .map(|p| p.id.as_str())
            .collect::<Vec<_>>(),
        ["first", "second"]
    );
}

fn candidates<'a>(query: &str, people: &'a [NamedPerson]) -> Vec<&'a NamedPerson> {
    let query = person_lookup_key(query);
    // Normalize each visible name once for both exact and word matches.
    // An exact name still wins even if a shared first name was seen first.
    let mut exact = Vec::new();
    let mut tokens = Vec::new();
    for person in people {
        let name = person_lookup_key(&person.name);
        if name == query {
            exact.push(person);
        } else if exact.is_empty() && name.split_whitespace().any(|word| word == query) {
            tokens.push(person);
        }
    }
    if !exact.is_empty() {
        return exact;
    }
    let len = query.chars().count();
    if !tokens.is_empty() || len < 3 {
        return tokens;
    }
    let max_distance = if len >= 6 {
        2
    } else if len >= 4 {
        1
    } else {
        0
    };
    let mut best = Vec::new();
    let mut lowest = max_distance;
    for person in people {
        let name = person_lookup_key(&person.name);
        let distance = if name.split_whitespace().any(|word| word.starts_with(&query)) {
            0
        } else if max_distance == 0 {
            continue;
        } else {
            std::iter::once(name.as_str())
                .chain(name.split_whitespace())
                .map(|word| levenshtein_ascii_ci(word, &query))
                .min()
                .unwrap_or(usize::MAX)
        };
        if distance < lowest {
            best.clear();
            lowest = distance;
        }
        if distance == lowest {
            best.push(person);
        }
    }
    best
}

fn resolve_rbac_people(
    requested_names: &[String],
    visible_people: &[NamedPerson],
    choices: &Choices,
) -> ResolvedPeopleOutcome {
    let mut resolved = Vec::new();
    let mut seen = HashSet::new();
    let mut unmatched = Vec::new();
    let mut ambiguous = Vec::new();
    for raw in requested_names {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let options = candidates(trimmed, visible_people);
        let selected = choices.get(&trimmed.to_lowercase());
        // An old choice never silently switches to another person when an
        // ACL, a name or the merged profile changes.
        let matched = match selected {
            Some(id) => options.iter().find(|p| &p.id == id).copied(),
            None if options.len() == 1 => options.first().copied(),
            _ => None,
        };
        let id = if let Some(p) = matched {
            p.id.clone()
        } else {
            if options.is_empty() {
                unmatched.push(trimmed.to_string());
            } else {
                ambiguous.push((
                    trimmed.to_owned(),
                    options.iter().map(|p| p.name.clone()).collect(),
                ));
            }
            UNMATCHED_PERSON_SENTINEL.to_string()
        };
        if seen.insert(id.clone()) {
            resolved.push(id);
        }
    }
    ResolvedPeopleOutcome {
        person_ids: (!resolved.is_empty()).then_some(resolved),
        unmatched,
        ambiguous,
    }
}

#[derive(serde::Deserialize)]
pub struct ChatPayload {
    #[serde(flatten)]
    request: SendChatMessageRequest,
    #[serde(default)]
    person_choices: Choices,
    #[serde(default)]
    after_message_id: Option<String>,
}

fn conversation_changed() -> AppError {
    AppError {
        details: Some(json!({"refresh_conversation": true})),
        ..AppError::conflict(
            "This conversation changed. Check the latest reply before sending again.",
        )
    }
}

fn build_search_request_from_plan(
    plan: &RouterPlan,
    person_ids: Option<Vec<String>>,
    exclude_person_ids: Option<Vec<String>>,
    limit: u32,
) -> SearchRequest {
    let semantic = plan
        .semantic_query
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let ocr = plan
        .ocr_terms
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let mode = match (&semantic, &ocr) {
        (Some(_), _) => SearchMode::Hybrid,
        (None, Some(_)) => SearchMode::Ocr,
        (None, None) => SearchMode::Filters,
    };

    let tags = if plan.tags.is_empty() {
        None
    } else {
        Some(plan.tags.clone())
    };

    SearchRequest {
        query: semantic.clone().or_else(|| ocr.clone()),
        ocr_query: if semantic.is_some() { ocr } else { None },
        mode,
        folder_id: None,
        person_ids,
        match_any_person: plan.match_any_person,
        exclude_person_ids,
        has_people: plan.has_people,
        min_faces: plan.min_faces,
        max_faces: plan.max_faces,
        tags,
        camera_model: plan.camera_model.clone(),
        lens_model: plan.lens_model.clone(),
        focal_length_min_mm: plan.focal_length_min_mm,
        focal_length_max_mm: plan.focal_length_max_mm,
        aperture_min_f: plan.aperture_min_f,
        aperture_max_f: plan.aperture_max_f,
        iso_min: plan.iso_min,
        iso_max: plan.iso_max,
        shutter_speed_min_sec: plan.shutter_speed_min_sec,
        shutter_speed_max_sec: plan.shutter_speed_max_sec,
        orientation: plan.orientation.clone(),
        sort_by: plan.sort_by.clone(),
        geo_query: plan.location_query.clone(),
        exclude_geo_query: plan.exclude_location_query.clone(),
        kind: plan.kind,
        exclude_kind: plan.exclude_kind,
        favorite: plan.favorite,
        date_from_ms: plan.date_from_ms,
        date_to_ms: plan.date_to_ms,
        limit: Some(limit),
        offset: None,
    }
}

fn build_rerank_caption_hint(hit: &SearchHit) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if let Some(title) = hit
        .asset
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(title.to_string());
    }
    if let Some(city) = hit
        .asset
        .geo_city
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(city.to_string());
    }
    if let Some(country) = hit
        .asset
        .geo_country
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(country.to_string());
    }
    if let Some(cam) = hit
        .asset
        .camera_model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(cam.to_string());
    }
    if let Some(ocr) = hit
        .ocr_snippet
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(ocr.to_string());
    }
    if !hit.match_reasons.is_empty() {
        parts.extend(hit.match_reasons.iter().cloned());
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" "))
    }
}

fn apply_vlm_rerank_order(hits: &mut Vec<SearchHit>, ordered_ids: &[(String, f32)]) {
    let top_count = hits.len().min(MAX_VLM_RERANK_CANDIDATES);
    if top_count == 0 {
        return;
    }

    let tail = hits.split_off(top_count);
    let original_order: Vec<String> = hits.iter().map(|h| h.asset.id.clone()).collect();
    let mut by_id: HashMap<String, SearchHit> =
        hits.drain(..).map(|h| (h.asset.id.clone(), h)).collect();

    let has_confident_hit = ordered_ids.iter().any(|(_, score)| *score >= 0.15);
    let mut strong = Vec::with_capacity(top_count);
    let mut demoted = Vec::new();
    for (asset_id, rerank_score) in ordered_ids {
        if let Some(mut hit) = by_id.remove(asset_id) {
            hit.score = *rerank_score;
            hit.match_reasons.push("VLM Reranked".to_string());
            if has_confident_hit && *rerank_score < 0.15 {
                demoted.push(hit);
            } else {
                strong.push(hit);
            }
        }
    }
    // Preserve original hybrid order for any remaining candidates not returned by the reranker.
    for asset_id in original_order {
        if let Some(hit) = by_id.remove(&asset_id) {
            strong.push(hit);
        }
    }
    strong.extend(tail);
    strong.extend(demoted);
    *hits = strong;
}

fn should_trigger_vlm_rerank(prompt: &str, plan: &RouterPlan) -> bool {
    // Never overwrite explicit deterministic sorts ("newest photos of dogs", "highest ISO", etc.).
    if let Some(sort_key) = plan.sort_by.as_deref() {
        if sort_key != "best" {
            return false;
        }
    }
    if plan.semantic_query.is_some() {
        return true;
    }
    // Pure "show me my favorites" has no visual prompt to rerank.
    if plan.favorite == Some(true) {
        return false;
    }
    let lower = prompt.to_ascii_lowercase();
    [
        "best",
        "cool",
        "standout",
        "highlight",
        "funniest",
        "funny",
        "smiling",
        "laughing",
        "happy",
        "candid",
        "dramatic",
        "sharpest",
        "wallpaper",
        "mood",
        "vibe",
        "aesthetic",
        "cute",
        "pretty",
        "looking at camera",
        "eye contact",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
}

fn strip_third_party_lens_brand(lens: &str) -> Option<String> {
    const BRANDS: &[&str] = &[
        "sigma",
        "tamron",
        "samyang",
        "tokina",
        "viltrox",
        "rokinon",
        "zeiss",
        "laowa",
        "ttartisan",
        "7artisans",
    ];
    let trimmed = lens.trim();
    let (first, rest) = trimmed.split_once(char::is_whitespace)?;
    let rest_trimmed = rest.trim();
    if !rest_trimmed.is_empty() && BRANDS.contains(&first.to_ascii_lowercase().as_str()) {
        Some(rest_trimmed.to_string())
    } else {
        None
    }
}

/// `GET /api/chat/sessions` (AuthSession; strictly scoped to `auth.user.id`).
pub async fn list_sessions(
    auth: AuthSession,
    State(state): State<Arc<AppState>>,
    Query(cursor): Query<SessionCursor>,
    headers: axum::http::HeaderMap,
) -> Result<Json<ChatSessionListResponse>, AppError> {
    let user_id = auth.user.id;
    // Clients without paging support retain the existing list API.
    let paged = headers.get("x-chat-preview").is_some_and(|h| h == "1");
    let mut items = state
        .db
        .read(move |conn| {
            if !paged {
                return repo::chat::list_chat_sessions(conn, &user_id);
            }
            let before = cursor.before_ms.zip(cursor.before_id.as_deref());
            repo::chat::session_page(conn, &user_id, before, 51)
        })
        .await?;
    let has_older = paged && items.len() > 50;
    if has_older {
        items.truncate(50);
    }
    Ok(Json(ChatSessionListResponse { items, has_older }))
}

/// `POST /api/chat/sessions` (AuthSession -> `201 Created`).
pub async fn create_session(
    auth: AuthSession,
    State(state): State<Arc<AppState>>,
    ApiJson(req): ApiJson<CreateChatSessionRequest>,
) -> Result<(StatusCode, Json<CreateChatSessionResponse>), AppError> {
    let user_id = auth.user.id;
    let title = req
        .title
        .as_deref()
        .map(str::trim)
        .map(|s| s.chars().take(120).collect::<String>())
        .unwrap_or_default();
    let now_ms = Utc::now().timestamp_millis();

    let session = state
        .db
        .write_chat(move |conn| repo::chat::create_chat_session(conn, &user_id, &title, now_ms))
        .await?;

    Ok((
        StatusCode::CREATED,
        Json(CreateChatSessionResponse { session }),
    ))
}

#[derive(Default, serde::Deserialize)]
pub struct History {
    pub offset: Option<u32>,
    pub before_message_id: Option<String>,
}

/// `GET /api/chat/sessions/{id}` (AuthSession + RbacContext; `404` if missing or owned by another user).
pub async fn get_session(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    AxumPath(session_id): AxumPath<String>,
    Query(history): Query<History>,
    headers: axum::http::HeaderMap,
) -> Result<Json<ChatSessionDetailResponse>, AppError> {
    let user_id = rbac.auth.user.id;
    let scope = rbac.scope;

    let previews = headers.get("x-chat-preview").is_some_and(|h| h == "1");
    let (session, stored_messages, summaries, has_older, more_hits) = state
        .db
        .read(move |conn| {
            // A concurrent turn updates both filters and messages. Recovery
            // needs them from the same point in the conversation.
            let snapshot = conn.unchecked_transaction()?;
            let conn = &*snapshot;
            let Some(session) = repo::chat::get_chat_session(conn, &user_id, &session_id)? else {
                return Err(DbError::NotFound("Chat session not found.".to_string()));
            };
            let mut stored = if let Some(anchor) = history.before_message_id {
                repo::chat::chat_before(conn, &session_id, &anchor, 21)?
            } else {
                repo::chat::chat_page(conn, &session_id, 21, history.offset.unwrap_or(0).into())?
            };
            let has_older = stored.len() > 20;
            if has_older {
                stored.remove(0);
            }
            let mut more_hits = Vec::new();
            let mut ids = HashSet::new();
            for msg in &mut stored {
                if previews && msg.hit_refs.len() > CHAT_PREVIEW_HITS {
                    msg.hit_refs.truncate(CHAT_PREVIEW_HITS);
                    more_hits.push(msg.id.clone());
                }
                ids.extend(msg.hit_refs.iter().map(|h| h.asset_id.clone()));
            }
            let asset_ids: Vec<_> = ids.into_iter().collect();
            let summaries = repo::search::load_asset_summaries_by_ids(conn, &scope, &asset_ids)?;
            Ok((session, stored, summaries, has_older, more_hits))
        })
        .await?;

    let messages = stored_messages
        .into_iter()
        .map(|msg| {
            let hits = hydrate_hits(msg.hit_refs, &summaries);
            ChatMessageView {
                id: msg.id,
                session_id: msg.session_id,
                role: msg.role,
                content: msg.content,
                plan: msg.plan,
                hits,
                remaining_hit_ids: Vec::new(),
                reranked: msg.reranked,
                planner_mode: msg.planner_mode,
                elapsed_ms: msg.elapsed_ms,
                created_at_ms: msg.created_at_ms,
            }
        })
        .collect();

    Ok(Json(ChatSessionDetailResponse {
        session,
        messages,
        has_older,
        more_hits,
    }))
}

pub async fn message_hits(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    AxumPath((session, message)): AxumPath<(String, String)>,
) -> Result<Json<Vec<SearchHit>>, AppError> {
    let items = state
        .db
        .read(move |conn| {
            let refs = repo::chat::message_hits(conn, &rbac.auth.user.id, &session, &message)?
                .ok_or_else(|| DbError::NotFound("Reply not found.".into()))?;
            let ids = refs.iter().map(|h| h.asset_id.clone()).collect::<Vec<_>>();
            let summaries = repo::search::load_asset_summaries_by_ids(conn, &rbac.scope, &ids)?;
            Ok(hydrate_hits(refs, &summaries))
        })
        .await?;
    Ok(Json(items))
}

fn hydrate_hits(
    refs: Vec<ChatHitRef>,
    summaries: &HashMap<String, truongphoto_core::AssetSummary>,
) -> Vec<SearchHit> {
    refs.into_iter()
        .filter_map(|href| {
            summaries
                .get(&href.asset_id)
                .cloned()
                .map(|asset| SearchHit {
                    asset,
                    score: href.score,
                    timestamp_sec: href.timestamp_sec,
                    match_reasons: Vec::new(),
                    ocr_snippet: None,
                })
        })
        .collect()
}

/// `DELETE /api/chat/sessions/{id}` (AuthSession; `204 No Content`, `404` if missing or owned by another user).
pub async fn delete_session(
    auth: AuthSession,
    State(state): State<Arc<AppState>>,
    AxumPath(session_id): AxumPath<String>,
) -> Result<StatusCode, AppError> {
    let user_id = auth.user.id;
    let host = Arc::clone(&state);
    let deleted = state
        .db
        .write_chat(move |conn| {
            let deleted = repo::chat::delete_chat_session(conn, &user_id, &session_id)?;
            if deleted {
                host.resources.stop_session(&user_id, &session_id);
            }
            Ok(deleted)
        })
        .await?;

    if !deleted {
        return Err(AppError::not_found("Chat session not found."));
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum LibraryQuestion {
    Welcome,
    Thanks,
    Gear,
    Overview(ChatDetail),
    Totals,
    MediaTotals,
    Peak(CalendarPeriod, ChatMedia),
}

/// Only unqualified questions have an exact whole-library answer. Leave
/// "photos of Morgan", "in April" and "of these" on the filtered path.
fn library_question(lower: &str) -> Option<LibraryQuestion> {
    let request = lower.trim().trim_end_matches(['?', '.', '!']).trim_end();
    match request {
        "hi" | "hello" | "hey" | "yo" | "sup" | "help" | "what can you do" => {
            return Some(LibraryQuestion::Welcome);
        }
        "thanks" | "thank you" => return Some(LibraryQuestion::Thanks),
        "what cameras do i use"
        | "which cameras do i use"
        | "what camera do i use"
        | "what lenses do i use"
        | "which lenses do i use"
        | "what gear do i use"
        | "what equipment do i use"
        | "what is my most used camera"
        | "what is my most used lens"
        | "which camera do i use the most"
        | "which lens do i use the most" => return Some(LibraryQuestion::Gear),
        "who is in my photos"
        | "who's in my photos"
        | "who is in my library"
        | "who are in my pics"
        | "who are the people in my library"
        | "list people in my library" => {
            return Some(LibraryQuestion::Overview(ChatDetail::People))
        }
        "what's in my library"
        | "what is in my library"
        | "tell me about my photos"
        | "summarize my library" => return Some(LibraryQuestion::Overview(ChatDetail::Full)),
        "which folders are in my library"
        | "what folders are in my library"
        | "list folders in my library"
        | "what trips or folders do i have"
        | "what folders do i have" => {
            return Some(LibraryQuestion::Overview(ChatDetail::Collections))
        }
        _ => {}
    }
    if let Some(what) = request.strip_prefix("how many ") {
        let what = what.strip_suffix(" in total").unwrap_or(what);
        let subject = [
            " do i have",
            " are in my library",
            " are in the library",
            " in my library",
            " are in my photo library",
            " are in my collection",
        ]
        .iter()
        .find_map(|suffix| what.strip_suffix(suffix))?;
        return match subject {
            "items"
            | "files"
            | "favorites"
            | "favourites"
            | "items and favorites"
            | "items and favourites"
            | "files and favorites"
            | "files and favourites" => Some(LibraryQuestion::Totals),
            "photos"
            | "pictures"
            | "images"
            | "videos"
            | "photos and videos"
            | "pictures and videos" => Some(LibraryQuestion::MediaTotals),
            _ => None,
        };
    }
    let question = request
        .strip_prefix("what ")
        .or_else(|| request.strip_prefix("which "))?;
    let (unit, rest) = question.split_once(' ')?;
    let period = match unit {
        "year" => CalendarPeriod::Year,
        "month" => CalendarPeriod::Month,
        _ => return None,
    };
    let subject = [
        "has the most ",
        "had the most ",
        "did i take the most ",
        "did i shoot the most ",
    ]
    .iter()
    .find_map(|p| rest.strip_prefix(p))?;
    let media = match subject.strip_suffix(" in my library").unwrap_or(subject) {
        "photos" | "pictures" | "images" => ChatMedia::Photos,
        "videos" => ChatMedia::Videos,
        "items" | "files" | "photos and videos" => ChatMedia::All,
        _ => return None,
    };
    Some(LibraryQuestion::Peak(period, media))
}

fn counted(count: i64, name: &str) -> String {
    let plural = if count == 1 { "" } else { "s" };
    format!("{count} {name}{plural}")
}

fn peak_reply(media: ChatMedia, peak: Option<PeakPeriod>) -> String {
    let noun = match media {
        ChatMedia::All => "item",
        ChatMedia::Photos => "photo",
        ChatMedia::Videos => "video",
    };
    let Some(PeakPeriod { label, count, tied }) = peak else {
        return format!("I found no {noun}s with a capture date in your library.");
    };
    let verb = if tied { "tied for" } else { "had" };
    format!("{label} {verb} the most {noun}s ({count}).")
}

/// Photo queries already have scope-aware place and file matching. Loading
/// the date, tag and GPS breakdown for "striped" or "a beach trip" makes an
/// ordinary search scan the whole library before it can start matching.
fn library_detail(
    lower: &str,
    question: Option<LibraryQuestion>,
    direct: bool,
) -> Option<ChatDetail> {
    let request = lower.trim_matches(|c: char| !c.is_alphanumeric());
    if let Some(question) = question {
        return match question {
            LibraryQuestion::Overview(detail) if direct => Some(detail),
            LibraryQuestion::Overview(_) => Some(ChatDetail::Full),
            _ => None,
        };
    }
    if request.starts_with("how many ")
        && [" from ", " with ", " of ", " in "]
            .iter()
            .any(|prep| request.contains(prep))
        && !request.ends_with("in my library")
    {
        return None;
    }
    (truongphoto_ai::chat::sidecar::is_meta_library_question(lower)
        || ["my trips", "my folders", "my places", "my albums"]
            .iter()
            .any(|p| request.ends_with(p)))
    .then_some(ChatDetail::Full)
}

fn library_totals(summary: &repo::search::LibraryChatSummary, by_media: bool) -> String {
    let (first, second) = if by_media {
        // Live and motion photos and paired raw files are one photo each,
        // in line with the Memories view.
        let videos = summary
            .kind_counts
            .iter()
            .find(|(kind, _)| kind == "video")
            .map_or(0, |(_, n)| *n);
        (
            counted(summary.total_assets - videos, "photo"),
            counted(videos, "video"),
        )
    } else {
        (
            counted(summary.total_assets, "item"),
            counted(summary.favorite_count, "favorite"),
        )
    };
    format!("Your library has {first} and {second}.")
}

/// This library-wide suggestion already names an exact sort. A subject,
/// location, person or refinement still needs the normal request router.
fn library_top_picks(lower: &str) -> Option<RouterPlan> {
    let text = lower.trim().trim_end_matches(['.', '!', '?']).trim_end();
    let target = ["show me ", "show ", "find ", "get "]
        .into_iter()
        .find_map(|prefix| text.strip_prefix(prefix))
        .unwrap_or(text);
    if !matches!(
        target,
        "my best photos" | "my best pictures" | "my best shots" | "highlights from my photos"
    ) {
        return None;
    }
    Some(RouterPlan {
        intent: Some("search".into()),
        clear_prior_filters: true,
        exclude_kind: Some(truongphoto_core::AssetKind::Video),
        sort_by: Some("best".into()),
        assistant_reply: "Your favorites and ratings help determine the top picks.".into(),
        follow_up_suggestions: vec![
            "Only favorites".into(),
            "Show my newest still photos".into(),
        ],
        ..Default::default()
    })
}

fn count_plan(assistant_reply: String) -> RouterPlan {
    RouterPlan {
        intent: Some("answer".into()),
        clear_prior_filters: true,
        assistant_reply,
        ..Default::default()
    }
}

fn synthesize_grounded_answer(
    prompt: &str,
    summary: &repo::search::LibraryChatSummary,
    cameras: &[String],
    lenses: &[String],
) -> String {
    let lower = prompt.to_ascii_lowercase();

    let people_list: Vec<String> = summary
        .person_counts
        .iter()
        .take(12)
        .map(|(name, cnt)| format!("{name} ({cnt})"))
        .collect();
    let folders_list: Vec<String> = summary
        .folders
        .iter()
        .take(8)
        .map(|(name, cnt)| format!("{name} ({cnt})"))
        .collect();

    if lower.contains("who") || lower.contains("people") {
        if people_list.is_empty() {
            return format!(
                "You have {} items in your library, and no named people are tagged yet. You can name detected faces in the People view.",
                summary.total_assets
            );
        }
        return format!(
            "Named people in your library include {}. Each count is the number of items featuring that person.",
            people_list.join(", ")
        );
    }

    if lower.contains("camera")
        || lower.contains("lens")
        || lower.contains("gear")
        || lower.contains("equipment")
    {
        let ranked = |counts: &[(String, i64)], fallback: &[String]| {
            if counts.is_empty() {
                return fallback
                    .iter()
                    .take(8)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ");
            }
            counts
                .iter()
                .take(8)
                .map(|(name, n)| format!("{name} ({n})"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let cameras = ranked(&summary.camera_counts, cameras);
        let lenses = ranked(&summary.lens_counts, lenses);
        let mut details = Vec::new();
        if !cameras.is_empty() {
            details.push(format!("Your most used cameras include {cameras}."));
        }
        if !lenses.is_empty() {
            details.push(format!("Your most used lenses include {lenses}."));
        }
        return if details.is_empty() {
            "I couldn’t find camera or lens details in your library.".into()
        } else {
            details.join(" ")
        };
    }

    if lower.contains("month")
        || lower.contains("year")
        || lower.contains("when")
        || lower.contains("date")
    {
        let mut parts = Vec::new();
        if let Some((lo, hi)) = &summary.date_range {
            parts.push(format!("Your library spans {lo} to {hi}."));
        }
        if !summary.top_months.is_empty() {
            let months: Vec<String> = summary
                .top_months
                .iter()
                .take(6)
                .map(|(m, c)| format!("{m} ({c})"))
                .collect();
            parts.push(format!("Busiest months: {}.", months.join(", ")));
        }
        if !summary.year_counts.is_empty() {
            let years: Vec<String> = summary
                .year_counts
                .iter()
                .take(6)
                .map(|(y, c)| format!("{y} ({c})"))
                .collect();
            parts.push(format!("By year: {}.", years.join(", ")));
        }
        if !parts.is_empty() {
            return parts.join(" ");
        }
    }

    if lower.contains("folder")
        || lower.contains("trip")
        || lower.contains("event")
        || lower.contains("where")
        || lower.contains("place")
    {
        let places_list: Vec<String> = summary
            .top_places
            .iter()
            .take(8)
            .map(|(name, cnt)| format!("{name} ({cnt})"))
            .collect();
        let mut parts = Vec::new();
        if !folders_list.is_empty() {
            parts.push(format!("Main collections: {}.", folders_list.join(", ")));
        }
        if !places_list.is_empty() {
            parts.push(format!("Top GPS places: {}.", places_list.join(", ")));
        }
        if parts.is_empty() {
            return format!("Your library contains {} items.", summary.total_assets);
        }
        return format!(
            "Your library has {} items. {}",
            summary.total_assets,
            parts.join(" ")
        );
    }

    let mut parts = vec![format!("Your library has {} items", summary.total_assets)];
    if summary.favorite_count > 0 {
        parts.push(format!("({} favorites)", summary.favorite_count));
    }
    if let Some((lo, hi)) = &summary.date_range {
        parts.push(format!("spanning {lo} to {hi}"));
    }
    let mut sentence = format!("{}.", parts.join(" "));
    if !summary.kind_counts.is_empty() {
        let kinds: Vec<String> = summary
            .kind_counts
            .iter()
            .map(|(k, c)| format!("{k}: {c}"))
            .collect();
        sentence.push_str(&format!(" Breakdown: {}.", kinds.join(", ")));
    }
    if !folders_list.is_empty() {
        sentence.push_str(&format!(" Main collections: {}.", folders_list.join(", ")));
    }
    if !people_list.is_empty() {
        sentence.push_str(&format!(" Recognized people: {}.", people_list.join(", ")));
    }
    if !cameras.is_empty() {
        sentence.push_str(&format!(" Shot on {}.", cameras.join(", ")));
    }
    sentence
}

fn describe_zero_hit_filters(
    plan: &RouterPlan,
    unmatched_people: &[String],
    ambiguous_people: &[(String, Vec<String>)],
    known_people: &[String],
) -> String {
    if let Some((query_name, candidates)) = ambiguous_people.first() {
        let preview: Vec<&str> = candidates.iter().take(6).map(String::as_str).collect();
        return format!(
            "Multiple people match \"{query_name}\": {}. Which one did you mean?",
            preview.join(", ")
        );
    }
    if !unmatched_people.is_empty() {
        let missing = unmatched_people.join(", ");
        return if known_people.is_empty() {
            format!(
                "I couldn't find anyone named {missing} in your library — no people have been named yet."
            )
        } else {
            let preview: Vec<&str> = known_people.iter().take(8).map(String::as_str).collect();
            format!(
                "I don't have anyone named {missing} in your library. Known people are: {}.",
                preview.join(", ")
            )
        };
    }

    let mut parts: Vec<String> = Vec::new();
    if let Some(q) = plan.semantic_query.as_deref() {
        parts.push(format!("\"{q}\""));
    }
    if let Some(loc) = plan.location_query.as_deref() {
        parts.push(format!("location \"{loc}\""));
    }
    if let Some(ex_loc) = plan.exclude_location_query.as_deref() {
        parts.push(format!("excluding location \"{ex_loc}\""));
    }
    if !plan.person_names.is_empty() {
        let join = if plan.match_any_person {
            " or "
        } else {
            " and "
        };
        parts.push(format!("featuring {}", plan.person_names.join(join)));
    }
    if !plan.exclude_person_names.is_empty() {
        parts.push(format!(
            "excluding {}",
            plan.exclude_person_names.join(", ")
        ));
    }
    if let Some(hp) = plan.has_people {
        parts.push(if hp {
            "with people".to_string()
        } else {
            "without people".to_string()
        });
    }
    if let (Some(lo), Some(hi)) = (plan.min_faces, plan.max_faces) {
        parts.push(if lo == hi {
            format!("{lo} face(s)")
        } else {
            format!("{lo}–{hi} faces")
        });
    } else if plan.max_faces == Some(1) {
        parts.push("solo".to_string());
    } else if let Some(lo) = plan.min_faces {
        parts.push(format!("{lo}+ faces"));
    }
    if let Some(ocr) = plan.ocr_terms.as_deref() {
        parts.push(format!("text \"{ocr}\""));
    }
    if let Some(cam) = plan.camera_model.as_deref() {
        parts.push(format!("camera {cam}"));
    }
    if let Some(lens) = plan.lens_model.as_deref() {
        parts.push(format!("lens {lens}"));
    }
    if let (Some(lo), Some(hi)) = (plan.focal_length_min_mm, plan.focal_length_max_mm) {
        if (lo - hi).abs() < 0.05 {
            parts.push(format!("{lo:.0}mm"));
        } else {
            parts.push(format!("{lo:.0}–{hi:.0}mm"));
        }
    } else if let Some(lo) = plan.focal_length_min_mm {
        parts.push(format!("≥ {lo:.0}mm"));
    } else if let Some(hi) = plan.focal_length_max_mm {
        parts.push(format!("≤ {hi:.0}mm"));
    }
    if let (Some(lo), Some(hi)) = (plan.aperture_min_f, plan.aperture_max_f) {
        if (lo - hi).abs() < 0.05 {
            parts.push(format!("f/{lo:.1}"));
        } else {
            parts.push(format!("f/{lo:.1}–f/{hi:.1}"));
        }
    } else if let Some(lo) = plan.aperture_min_f {
        parts.push(format!("≥ f/{lo:.1}"));
    } else if let Some(hi) = plan.aperture_max_f {
        parts.push(format!("≤ f/{hi:.1}"));
    }
    if let (Some(lo), Some(hi)) = (plan.iso_min, plan.iso_max) {
        if lo == hi {
            parts.push(format!("ISO {lo}"));
        } else {
            parts.push(format!("ISO {lo}–{hi}"));
        }
    } else if let Some(lo) = plan.iso_min {
        parts.push(format!("ISO ≥ {lo}"));
    } else if let Some(hi) = plan.iso_max {
        parts.push(format!("ISO ≤ {hi}"));
    }
    if plan.shutter_speed_min_sec.is_some() || plan.shutter_speed_max_sec.is_some() {
        parts.push("that shutter speed range".to_string());
    }
    if let Some(orient) = plan.orientation.as_deref() {
        parts.push(format!("{orient} orientation"));
    }
    if !plan.tags.is_empty() {
        parts.push(format!("tag {}", plan.tags.join(", ")));
    }
    if let Some(kind) = plan.kind {
        parts.push(format!("kind {kind:?}").to_ascii_lowercase());
    }
    if plan.favorite == Some(true) {
        parts.push("favorites".to_string());
    }
    if plan.date_from_ms.is_some() || plan.date_to_ms.is_some() {
        parts.push("that date range".to_string());
    }
    if parts.is_empty() {
        "I didn't find any matching photos or videos for those filters. Try broadening your request or asking what's in your library.".to_string()
    } else {
        format!(
            "I didn't find any photos or videos matching {}. Try removing a filter or broadening your search.",
            parts.join(", ")
        )
    }
}

fn build_zero_hit_relaxation_suggestions(
    plan: &RouterPlan,
    summary: &repo::search::LibraryChatSummary,
) -> Vec<String> {
    let mut out = Vec::new();
    if plan.location_query.is_some() {
        out.push("Remove the location filter".to_string());
    }
    if plan.date_from_ms.is_some() || plan.date_to_ms.is_some() {
        out.push("Remove the date filter".to_string());
    }
    if !plan.person_names.is_empty() {
        out.push("Remove the person filter".to_string());
    }
    if out.len() < 2 {
        if let Some((first_folder, _)) = summary.folders.first() {
            out.push(format!("Show me {first_folder}"));
        }
    }
    if out.len() < 3 {
        out.push("What's in my library?".to_string());
    }
    out.truncate(3);
    out
}

async fn refresh_chat_budget(
    state: &Arc<AppState>,
    turn: &crate::ai::resources::Turn,
    gpu_layers: u8,
) -> Result<(), AppError> {
    // The five-second monitor sample can be too high after a foreground
    // allocation, or too low after a process exits. Sample only memory,
    // and only for a real cold start or optional visual pass.
    let host = state.clone();
    tokio::task::spawn_blocking(move || host.resources.refresh_available_ram())
        .await
        .map_err(|e| AppError::internal(e.to_string()))?;
    turn.check()?;
    if gpu_layers > 0 {
        // A slow GPU driver must not hold up chat or cancellation indefinitely.
        let _ = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            state.resources.sample_gpu(true, 0),
        )
        .await;
        turn.check()?;
    }
    Ok(())
}

const MAX_CHAT_MESSAGE_CHARS: usize = 2_000;

fn chat_request_id(headers: &axum::http::HeaderMap) -> &str {
    headers
        .get("x-chat-request")
        .and_then(|v| v.to_str().ok())
        .filter(|s| s.len() <= 80)
        .unwrap_or_default()
}

/// `POST /api/chat/sessions/{id}/messages` (AuthSession + RbacContext; multi-turn RBAC-enforced hybrid search + optional Tier 3 VLM reranker).
pub async fn send_message(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    AxumPath(session_id): AxumPath<String>,
    headers: axum::http::HeaderMap,
    ApiJson(payload): ApiJson<ChatPayload>,
) -> Result<Json<SendChatMessageResponse>, AppError> {
    let req = payload.request;
    if payload.person_choices.len() > 32
        || payload
            .person_choices
            .iter()
            .any(|(k, v)| k.len() > 512 || v.len() > 128)
    {
        return Err(AppError::validation("Invalid person selection."));
    }
    let content = req.content.trim().to_string();
    if content.is_empty() {
        return Err(AppError::validation(
            "Chat message content cannot be empty.",
        ));
    }
    // Questions are short; a cap keeps one message from tying up the keyword parser and
    // every later prompt it is replayed into.
    if content.chars().count() > MAX_CHAT_MESSAGE_CHARS {
        return Err(AppError::validation(format!(
            "Messages can be at most {MAX_CHAT_MESSAGE_CHARS} characters."
        )));
    }

    let started = Instant::now();
    let request_id = chat_request_id(&headers).to_owned();
    let mut turn = {
        let _guard = state.resources.config_lock.lock().await;
        state.resources.begin(
            state.ai.pipeline(),
            rbac.auth.user.id.clone(),
            request_id,
            session_id.clone(),
        )?
    };
    let user_ts_ms = Utc::now().timestamp_millis();
    let user_id = rbac.auth.user.id.clone();
    let scope = rbac.scope.clone();
    let sid_read = session_id.clone();
    let anchor = payload.after_message_id;
    let read_anchor = anchor.clone();
    let lower = content.to_lowercase();
    let question = library_question(&lower);
    let direct_answer = state.resources.policy.read().mode != crate::ai::resources::Mode::Maximum;
    let top_picks = if direct_answer {
        library_top_picks(&lower)
    } else {
        None
    };
    let review_top_picks = top_picks.is_some();
    let clamped_tz_offset_min = req.tz_offset_minutes.map(|m| m.clamp(-14 * 60, 14 * 60));
    let requested = library_detail(&lower, question, direct_answer);
    let host = state.clone();
    let cancel = turn.lease.cancel.clone();
    let default_paths = state.default_paths.clone();

    let (
        session,
        control,
        answer_override,
        recent_turns,
        visible_people,
        known_cameras,
        known_lenses,
        library_summary,
        ai_state,
        settings,
    ) = state
        .db
        .read(move |conn| {
            // Pin the same SQLite snapshot for session, folder scope, people
            // and counts. An edit during this read invalidates the cache.
            let generation = host.db.any_generation();
            let snapshot = conn.unchecked_transaction()?;
            let conn = &*snapshot;
            let Some(session) = repo::chat::get_chat_session(conn, &user_id, &sid_read)? else {
                return Err(DbError::NotFound("Chat session not found.".to_string()));
            };
            // A previous request may have committed even if its response
            // never reached this window. Check before any search or inference.
            if !repo::chat::chat_at_message(conn, &sid_read, read_anchor.as_deref())? {
                return Ok(None);
            }
            let mut control = top_picks.or_else(|| {
                truongphoto_ai::chat::classic::filter_control(&lower, &session.active_filters)
            });
            let requested = requested.filter(|_| control.is_none() && !cancel.is_cancelled());
            let library_summary = if let Some(detail) = requested {
                CachedSummary::load(&host, conn, generation, &scope, detail, &cancel)?
            } else {
                repo::search::quick_chat_summary(conn, &scope)?
            };
            let names =
                |pairs: &[(String, i64)]| pairs.iter().map(|(s, _)| s.clone()).collect::<Vec<_>>();
            let cameras = names(&library_summary.camera_counts);
            let lenses = names(&library_summary.lens_counts);
            let mut answer_override = match question {
                Some(LibraryQuestion::Peak(period, media)) if !cancel.is_cancelled() => {
                    let peak = repo::search::peak_chat_period(
                        conn,
                        &scope,
                        period,
                        media,
                        clamped_tz_offset_min.unwrap_or_default(),
                    )?;
                    Some(peak_reply(media, peak))
                }
                Some(LibraryQuestion::Welcome) if direct_answer => Some(
                    "I can find photos by person, date, place or camera. Try “Show my newest still photos” or ask “Which year had the most photos?”".into(),
                ),
                Some(LibraryQuestion::Thanks) if direct_answer => Some("You’re welcome!".into()),
                Some(LibraryQuestion::Gear | LibraryQuestion::Overview(_)) if direct_answer => {
                    Some(synthesize_grounded_answer(&lower, &library_summary, &cameras, &lenses))
                }
                Some(LibraryQuestion::Totals) => Some(library_totals(&library_summary, false)),
                Some(LibraryQuestion::MediaTotals) => Some(library_totals(&library_summary, true)),
                _ => None,
            };
            if direct_answer {
                control = answer_override.take().map(count_plan).or(control);
            }
            let recent = if control.is_some() {
                Vec::new()
            } else {
                repo::chat::recent_text(conn, &sid_read, RECENT_TURNS_WINDOW as i64)?
            };
            let people = if control
                .as_ref()
                .is_some_and(|p| p.person_names.is_empty() && p.exclude_person_names.is_empty())
            {
                Vec::new()
            } else {
                repo::people::named_people(conn, &scope)?
            };
            let ai_state = repo::ai::get_ai_index_state(conn)?;
            let settings = repo::settings::load_app_settings(conn, &default_paths)?;
            Ok(Some((
                session,
                control,
                answer_override,
                recent,
                people,
                cameras,
                lenses,
                library_summary,
                ai_state,
                settings,
            )))
        })
        .await?
        .ok_or_else(conversation_changed)?;

    let known_person_names: Vec<String> = visible_people
        .iter()
        .map(|p| p.name.trim())
        .filter(|n| !n.is_empty())
        .map(str::to_string)
        .collect();

    let library_context = LibraryChatContext {
        total_assets: library_summary.total_assets,
        favorite_count: library_summary.favorite_count,
        kind_counts: library_summary.kind_counts.clone(),
        date_range: library_summary.date_range.clone(),
        known_folders: library_summary
            .folders
            .iter()
            .map(|(name, cnt)| format!("{name} ({cnt})"))
            .collect(),
        top_tags: library_summary.top_tags.clone(),
        person_counts: library_summary.person_counts.clone(),
        camera_counts: library_summary.camera_counts.clone(),
        lens_counts: library_summary.lens_counts.clone(),
        top_places: library_summary.top_places.clone(),
        year_counts: library_summary.year_counts.clone(),
        top_months: library_summary.top_months.clone(),
    };

    // Apply client's timezone offset (minutes east of UTC, clamped to valid ±14h) so relative date
    // cues like "today", "yesterday", and "last weekend" match the user's local calendar date.
    let local_now = match clamped_tz_offset_min {
        Some(offset_min) => Utc::now() + chrono::Duration::minutes(i64::from(offset_min)),
        None => Utc::now(),
    };

    let turn_input = ChatTurnInput {
        user_message: content.clone(),
        prior_filters: session.active_filters.clone(),
        recent_turns,
        known_person_names,
        known_cameras: known_cameras.clone(),
        known_lenses: known_lenses.clone(),
        library: library_context,
        current_date_utc: local_now,
        tz_offset_minutes: clamped_tz_offset_min,
    };

    turn.check()?;
    let policy = state.resources.policy.read().clone();
    // Direct filters, including named people, need neither a GPU sample nor
    // a model launch. Keep Maximum available for testing every model request.
    let editing_filters = control.is_some();
    let filter_only = editing_filters
        || (policy.mode == crate::ai::resources::Mode::Balanced
            && ai_state.active_chat_tier != ChatTier::Tier0
            && truongphoto_ai::chat::classic::is_filter_only_request(&turn_input));
    let cold_start = !filter_only
        && policy.mode == crate::ai::resources::Mode::Balanced
        && ai_state.active_chat_tier != ChatTier::Tier0
        && !state.ai.pipeline().chat.is_loaded()
        && !state.resources.constrained();
    if cold_start {
        refresh_chat_budget(&state, &turn, policy.gpu_layers).await?;
    }
    let limited = state.resources.constrained()
        || state.resources.cold_start_limited(
            &state.hardware,
            ai_state.active_chat_tier,
            false,
            state.ai.pipeline().chat.is_loaded(),
        );
    let active_chat_tier = if limited || filter_only {
        ChatTier::Tier0
    } else {
        ai_state.active_chat_tier
    };
    let key = blake3::hash(
        format!(
            "{:?}:{:?}:{:?}:{}:{:?}:{:?}",
            rbac.auth.user.id,
            rbac.scope,
            session.id,
            session.updated_at_ms,
            req.tz_offset_minutes,
            content
        )
        .as_bytes(),
    )
    .to_hex()
    .to_string();
    let reuse = if payload.person_choices.is_empty() {
        None
    } else {
        let mut pending = state.resources.pending_plan.lock();
        if pending
            .as_ref()
            .is_some_and(|(at, k, _)| k == &key && at.elapsed().as_secs() < 180)
        {
            pending.take().map(|(_, _, p)| p)
        } else {
            None
        }
    };
    let mut plan = if let Some(plan) = control.or(reuse) {
        plan
    } else {
        let lease = turn.lease.clone();
        let pipeline = Arc::clone(state.ai.pipeline());
        tokio::task::spawn_blocking(move || {
            let _lease = lease;
            pipeline.chat.route_turn(active_chat_tier, &turn_input)
        })
        .await
        .map_err(|e| AppError::internal(format!("Chat router worker panicked: {e}")))?
        .map_err(|e| match e {
            truongphoto_ai::AiError::Cancelled => AppError::conflict("Request stopped."),
            other => AppError::internal(format!("Chat query routing failed: {other}")),
        })?
    };

    turn.check()?;
    if cold_start && policy.gpu_layers > 0 && state.ai.pipeline().chat.is_loaded() {
        // The pre-launch estimate can overstate free VRAM by several GiB
        // until the next regular sample. A visual pass must not use it.
        state.resources.invalidate_gpu_sample();
    }
    // Maximum still exercises the selected model. The counters always come
    // from this user's library, even if a model returned a search instead.
    if let Some(answer) = answer_override {
        plan = count_plan(answer);
    }
    let is_answer_only = plan.intent.as_deref() == Some("answer");
    // Removing a single chip replaces the filter snapshot but preserves
    // the identities selected for any names that are still present.
    plan.person_choices = if plan.clear_prior_filters && !editing_filters {
        Choices::new()
    } else {
        session.active_filters.person_choices.clone()
    };
    plan.person_choices.extend(payload.person_choices);
    plan.person_choices.retain(|key, _| {
        !is_answer_only
            && plan
                .person_names
                .iter()
                .chain(&plan.exclude_person_names)
                .any(|n| n.trim().to_lowercase() == *key)
    });
    let resolve = |names: &[String]| {
        resolve_rbac_people(
            if is_answer_only { &[] } else { names },
            &visible_people,
            &plan.person_choices,
        )
    };
    let includes = resolve(&plan.person_names);
    let excludes = resolve(&plan.exclude_person_names);
    if let Some((name, _)) = includes
        .ambiguous
        .first()
        .or_else(|| excludes.ambiguous.first())
    {
        let ids = candidates(name, &visible_people)
            .into_iter()
            .take(100)
            .map(|p| p.id.clone())
            .collect::<Vec<_>>();
        let scope = rbac.scope.clone();
        let people = state
            .db
            .read(move |db| {
                let mut people = Vec::new();
                for id in ids {
                    if let Some(p) =
                        repo::people::get_person_by_id(db, &scope, &id)?.filter(|p| !p.is_hidden)
                    {
                        people.push(p);
                    }
                }
                Ok(people)
            })
            .await?;
        turn.check()?;
        *state.resources.pending_plan.lock() = Some((Instant::now(), key, plan.clone()));
        turn.finish();
        return Err(AppError::validation_with_details(
            format!("Which {name} do you mean?"),
            json!({"choose_person":name.to_lowercase(),"people":people}),
        ));
    }
    if let Some(name) = excludes.unmatched.first() {
        return Err(AppError::validation(format!(
            "I couldn’t identify “{name}” to exclude. Check their name in People."
        )));
    }
    let unmatched_people = includes.unmatched;
    let ambiguous_people = includes.ambiguous;
    let person_ids = includes.person_ids;
    let exclude_person_ids = excludes.person_ids;
    let search_limit = req
        .limit
        .unwrap_or(DEFAULT_CHAT_LIMIT)
        .clamp(1, MAX_CHAT_LIMIT) as u32;
    let search_req =
        build_search_request_from_plan(&plan, person_ids, exclude_person_ids, search_limit);

    let has_any_search_criteria = !is_answer_only
        && (search_req.query.is_some()
            || search_req.ocr_query.is_some()
            || search_req.person_ids.is_some()
            || search_req.exclude_person_ids.is_some()
            || search_req.has_people.is_some()
            || search_req.min_faces.is_some()
            || search_req.max_faces.is_some()
            || search_req.tags.is_some()
            || search_req.camera_model.is_some()
            || search_req.lens_model.is_some()
            || search_req.focal_length_min_mm.is_some()
            || search_req.focal_length_max_mm.is_some()
            || search_req.aperture_min_f.is_some()
            || search_req.aperture_max_f.is_some()
            || search_req.iso_min.is_some()
            || search_req.iso_max.is_some()
            || search_req.shutter_speed_min_sec.is_some()
            || search_req.shutter_speed_max_sec.is_some()
            || search_req.orientation.is_some()
            || search_req.sort_by.is_some()
            || search_req.geo_query.is_some()
            || search_req.exclude_geo_query.is_some()
            || search_req.kind.is_some()
            || search_req.exclude_kind.is_some()
            || search_req.favorite.is_some()
            || search_req.date_from_ms.is_some()
            || search_req.date_to_ms.is_some());

    let mut search_resp = if has_any_search_criteria {
        let primary = execute_hybrid_search(
            &state,
            &rbac,
            search_req.clone(),
            !limited,
            Some(turn.lease.clone()),
        )
        .await?;
        // Zero-hit third-party lens brand-prefix fallback (e.g. user asks "Sigma 18-50mm" while
        // EXIF lens_model stores "18-50mm F2.8 DC DN | Contemporary 021").
        if primary.total_count == 0 {
            if let Some(stripped_lens) = search_req
                .lens_model
                .as_deref()
                .and_then(strip_third_party_lens_brand)
            {
                let mut retry_req = search_req;
                retry_req.lens_model = Some(stripped_lens);
                execute_hybrid_search(&state, &rbac, retry_req, !limited, Some(turn.lease.clone()))
                    .await?
            } else {
                primary
            }
        } else {
            primary
        }
    } else {
        truongphoto_core::SearchResponse {
            items: Vec::new(),
            total_count: 0,
            planner_mode: truongphoto_core::PlannerMode::SqlOnly,
            elapsed_ms: 0,
        }
    };
    turn.check()?;
    let mut reranked = false;

    // A direct top-picks sort skips text inference, but the selected
    // visual check can still start once we have images and a fresh budget.
    let visual_tier = if review_top_picks {
        ai_state.active_chat_tier
    } else {
        active_chat_tier
    };
    let wants_visual = visual_tier.supports_visual_rerank()
        && !state.resources.constrained()
        && ai_state.vlm_rerank_enabled
        && search_resp.items.len() >= 2
        && should_trigger_vlm_rerank(&content, &plan)
        && !state.ai.pipeline().chat.runtime_info().fallback;
    if wants_visual && policy.mode == crate::ai::resources::Mode::Balanced {
        // The text model and search encoder may both have loaded since
        // admission. Measure again before allocating the optional projector.
        refresh_chat_budget(&state, &turn, policy.gpu_layers).await?;
    }
    if wants_visual
        && !state.resources.visual_limited(
            &state.hardware,
            visual_tier,
            state.ai.pipeline().chat.is_loaded(),
        )
    {
        let thumbs_dir = PathBuf::from(&settings.thumbnails_dir);
        // Pick the first usable images within the same ten search hits.
        // On a CPU the full input can outlast the review timeout.
        let image_limit = policy.options(true).visual_limit(MAX_VLM_RERANK_CANDIDATES);
        let candidate_meta: Vec<(String, f32, Option<String>, Option<String>)> = search_resp
            .items
            .iter()
            .take(MAX_VLM_RERANK_CANDIDATES)
            .map(|hit| {
                (
                    hit.asset.id.clone(),
                    hit.score,
                    hit.asset.thumb_rel_path.clone(),
                    build_rerank_caption_hint(hit),
                )
            })
            .collect();

        let pipeline = Arc::clone(state.ai.pipeline());
        // Pass the effective visual intent (combining active semantic_query with follow-up text
        // when they differ, e.g. Turn 1 "sunset over mountains" -> Turn 2 "only vertical ones").
        let query_for_vlm = match plan
            .semantic_query
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(sq)
                if !content
                    .to_ascii_lowercase()
                    .contains(&sq.to_ascii_lowercase()) =>
            {
                format!("{sq} ({content})")
            }
            Some(sq) => sq.to_string(),
            None => content.clone(),
        };

        turn.check()?;
        let lease = turn.lease.clone();
        let host = Arc::clone(&state);
        lease.begin_review();
        let rerank_outcome = tokio::task::spawn_blocking(move || {
            let candidates: Vec<RerankCandidate> = candidate_meta
                .into_iter()
                .take_while(|_| lease.reviewing())
                .filter_map(|(asset_id, score, thumb_rel, caption_hint)| {
                    let thumb_bytes = thumb_rel
                        .as_deref()
                        .and_then(|rel| safe_join_relative(&thumbs_dir, rel))
                        .and_then(read_vlm_thumbnail)?;
                    Some(RerankCandidate {
                        asset_id,
                        score,
                        thumb_bytes,
                        caption_hint,
                    })
                })
                .take(image_limit)
                .collect();
            if !lease.reviewing()
                || host.resources.visual_limited(
                    &host.hardware,
                    visual_tier,
                    pipeline.chat.is_loaded(),
                )
            {
                return Ok(None);
            }
            let result = pipeline
                .chat
                .rerank_thumbnails(visual_tier, &query_for_vlm, &candidates);
            if policy.mode == crate::ai::resources::Mode::Balanced
                && pipeline.chat.runtime_info().visual
            {
                host.resources
                    .evict_chat(&pipeline, std::time::Duration::ZERO);
            }
            result
        })
        .await
        .map_err(|e| AppError::internal(format!("VLM reranker worker panicked: {e}")))?;

        turn.check()?;
        // A skip can arrive while the response is already in transit from
        // the model. If it won, discard both its scores and its observation.
        let rerank_outcome = if turn.lease.finish_review() {
            rerank_outcome
        } else {
            Ok(None)
        };
        match rerank_outcome {
            Ok(Some(rerank_res)) if rerank_res.ordered_asset_ids.len() >= 2 => {
                apply_vlm_rerank_order(&mut search_resp.items, &rerank_res.ordered_asset_ids);
                reranked = true;
                if let Some(obs) = rerank_res
                    .observation
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    if plan.assistant_reply.trim().is_empty() {
                        plan.assistant_reply = obs.to_string();
                    } else {
                        plan.assistant_reply = format!("{} {}", plan.assistant_reply.trim(), obs);
                    }
                }
            }
            Ok(_) => {}
            Err(err) => {
                tracing::warn!(error = %err, "Thumbnail review failed, keeping original search order");
            }
        }
    }

    let known_people_for_msg: Vec<String> = visible_people
        .iter()
        .map(|p| p.name.trim())
        .filter(|n| !n.is_empty())
        .take(8)
        .map(str::to_string)
        .collect();

    if is_answer_only {
        let lower_reply = plan.assistant_reply.trim().to_ascii_lowercase();
        let needs_fallback = lower_reply.is_empty()
            || lower_reply.contains("didn't find")
            || lower_reply.contains("no match")
            || lower_reply.starts_with("here are your photos")
            || lower_reply.starts_with("showing photos");
        if needs_fallback {
            plan.assistant_reply = synthesize_grounded_answer(
                &content,
                &library_summary,
                &known_cameras,
                &known_lenses,
            );
        }
        if plan.follow_up_suggestions.is_empty() {
            if let Some((first_person, _)) = library_summary.person_counts.first() {
                plan.follow_up_suggestions
                    .push(format!("Show me photos of {first_person}"));
            }
            if let Some((first_folder, _)) = library_summary.folders.first() {
                plan.follow_up_suggestions
                    .push(format!("Show me {first_folder}"));
            } else if requested == Some(ChatDetail::People) && library_summary.total_assets > 0 {
                plan.follow_up_suggestions
                    .push("Which folders are in my library?".into());
            }
            plan.follow_up_suggestions
                .push("Show me my best photos".to_string());
        }
    } else if search_resp.items.is_empty()
        && (has_any_search_criteria || plan.assistant_reply.trim().is_empty())
    {
        // Compact initial searches can omit prose. They still need the same
        // explanation and relevant filter-removal actions as a full reply.
        let lower = plan.assistant_reply.to_ascii_lowercase();
        if !ambiguous_people.is_empty()
            || !unmatched_people.is_empty()
            || (!lower.contains("no match")
                && !lower.contains("couldn't find")
                && !lower.contains("didn't find")
                && !lower.contains("none found"))
        {
            plan.assistant_reply = describe_zero_hit_filters(
                &plan,
                &unmatched_people,
                &ambiguous_people,
                &known_people_for_msg,
            );
        }
        if let Some((_, candidates)) = ambiguous_people.first() {
            plan.follow_up_suggestions = candidates
                .iter()
                .take(3)
                .map(|full_name| format!("Show me photos of {full_name}"))
                .collect();
        } else {
            plan.follow_up_suggestions =
                build_zero_hit_relaxation_suggestions(&plan, &library_summary);
        }
    } else if plan.assistant_reply.trim().is_empty() {
        plan.assistant_reply = match search_resp.total_count {
            1 => "Found 1 matching item.".to_string(),
            count => format!("Found {count} matching items."),
        };
    } else if has_any_search_criteria && !search_resp.items.is_empty() {
        // Ground exact count / existence questions ("how many photos of Sebastian", "do I have any ...")
        // with the real SQL/hybrid total_count instead of leaving a generic or guessed reply.
        let lp = content.to_ascii_lowercase();
        if lp.contains("how many") || lp.starts_with("do i have") || lp.starts_with("are there any")
        {
            let count_str = search_resp.total_count.to_string();
            let has_exact_count_token = plan
                .assistant_reply
                .split(|c: char| !c.is_ascii_alphanumeric())
                .any(|tok| tok == count_str);
            if !has_exact_count_token {
                let prefix = format!(
                    "Found {} matching {}.",
                    search_resp.total_count,
                    if search_resp.total_count == 1 {
                        "item"
                    } else {
                        "items"
                    }
                );
                if plan.assistant_reply.trim().is_empty() {
                    plan.assistant_reply = prefix;
                } else {
                    plan.assistant_reply = format!("{prefix} {}", plan.assistant_reply.trim());
                }
            }
        }
    }

    let elapsed_ms = started.elapsed().as_millis() as u64;
    // Keep turns ordered through wall-clock corrections or a rapid follow-up.
    let user_ts_ms = user_ts_ms.max(session.updated_at_ms.saturating_add(1));
    let asst_ts_ms = Utc::now()
        .timestamp_millis()
        .max(user_ts_ms.saturating_add(1));
    let hit_refs: Vec<ChatHitRef> = search_resp
        .items
        .iter()
        .map(|hit| ChatHitRef {
            asset_id: hit.asset.id.clone(),
            score: hit.score,
            timestamp_sec: hit.timestamp_sec,
        })
        .collect();

    let updated_title = if session.title == "New Chat" {
        Some(auto_title_from_prompt(&content))
    } else {
        None
    };

    let lower_prompt = content.to_ascii_lowercase();
    let explicit_reset = [
        "start over",
        "reset",
        "clear filter",
        "clear all",
        "clear the",
        "clear search",
        "new search",
        "nevermind",
        "never mind",
        "forget that",
        "scratch that",
        "remove the",
        "remove filter",
        "drop the",
    ]
    .iter()
    .any(|kw| lower_prompt.contains(kw))
        || lower_prompt.trim() == "clear";
    let mut persisted_filters = if is_answer_only
        || (!has_any_search_criteria && !explicit_reset && !plan.clear_prior_filters)
    {
        session.active_filters.clone()
    } else {
        plan.clone()
    };
    // Never persist unmatched or ambiguous person names into session active_filters so a typo
    // or ambiguous name cannot silently poison subsequent conversational turns.
    if !unmatched_people.is_empty() || !ambiguous_people.is_empty() {
        let bad_names: std::collections::HashSet<String> = unmatched_people
            .iter()
            .chain(ambiguous_people.iter().map(|(raw, _)| raw))
            .map(|s| s.trim().to_ascii_lowercase())
            .collect();
        persisted_filters
            .person_names
            .retain(|name| !bad_names.contains(&name.trim().to_ascii_lowercase()));
        persisted_filters.match_any_person &= persisted_filters.person_names.len() > 1;
        persisted_filters
            .person_choices
            .retain(|name, _| !bad_names.contains(&name.to_ascii_lowercase()));
    }

    let user_id_write = rbac.auth.user.id.clone();
    let sid_write = session_id.clone();
    let user_content_write = content.clone();
    let asst_content_write = plan.assistant_reply.clone();
    let plan_write = plan.clone();
    let persisted_filters_write = persisted_filters.clone();
    let planner_mode = search_resp.planner_mode;

    turn.check()?;
    let save_lease = turn.lease.clone();
    let (stored_user, stored_asst) = state
        .db
        .write_chat(move |conn| {
            if save_lease.cancel.is_cancelled() {
                return Err(DbError::InvalidArgument("Request stopped.".into()));
            }
            let tx = conn.transaction()?;
            if !repo::chat::chat_at_message(&tx, &sid_write, anchor.as_deref())? {
                return Ok(None);
            }
            let user_msg = repo::chat::append_chat_message(
                &tx,
                &sid_write,
                ChatRole::User,
                &user_content_write,
                None,
                None,
                false,
                None,
                None,
                user_ts_ms,
            )?;
            let asst_msg = repo::chat::append_chat_message(
                &tx,
                &sid_write,
                ChatRole::Assistant,
                &asst_content_write,
                Some(&plan_write),
                Some(&hit_refs),
                reranked,
                Some(planner_mode),
                Some(elapsed_ms),
                asst_ts_ms,
            )?;
            repo::chat::update_chat_session_filters(
                &tx,
                &user_id_write,
                &sid_write,
                &persisted_filters_write,
                updated_title.as_deref(),
                asst_ts_ms,
            )?;
            if save_lease.cancel.is_cancelled() {
                return Err(DbError::InvalidArgument("Request stopped.".into()));
            }
            tx.commit()?;
            Ok(Some((user_msg, asst_msg)))
        })
        .await
        .map_err(|err| turn.check().err().unwrap_or_else(|| AppError::from(err)))?
        .ok_or_else(conversation_changed)?;

    let user_message = ChatMessageView {
        id: stored_user.id,
        session_id: stored_user.session_id,
        role: stored_user.role,
        content: stored_user.content,
        plan: None,
        hits: Vec::new(),
        remaining_hit_ids: Vec::new(),
        reranked: false,
        planner_mode: None,
        elapsed_ms: None,
        created_at_ms: stored_user.created_at_ms,
    };

    // Persist the full ordered hit list first. Opt-in clients only need the
    // first row of thumbnails and an ID list for lightbox navigation. Older
    // clients continue to receive the full results in both original fields.
    let (hits, remaining_hit_ids) = if headers.get("x-chat-preview").is_some_and(|h| h == "1") {
        let mut items = std::mem::take(&mut search_resp.items);
        let start = CHAT_PREVIEW_HITS.min(items.len());
        let ids = items.drain(start..).map(|hit| hit.asset.id).collect();
        (items, ids)
    } else {
        (search_resp.items.clone(), Vec::new())
    };
    let assistant_message = ChatMessageView {
        id: stored_asst.id,
        session_id: stored_asst.session_id,
        role: stored_asst.role,
        content: stored_asst.content,
        plan: stored_asst.plan,
        hits,
        remaining_hit_ids,
        reranked,
        planner_mode: Some(planner_mode),
        elapsed_ms: Some(elapsed_ms),
        created_at_ms: stored_asst.created_at_ms,
    };

    state
        .resources
        .last_reply_ms
        .store(elapsed_ms, std::sync::atomic::Ordering::Relaxed);
    turn.finish();
    Ok(Json(SendChatMessageResponse {
        user_message,
        assistant_message,
        active_filters: persisted_filters,
        hits: search_resp.items,
        total_count: search_resp.total_count,
        planner_mode,
        reranked,
        elapsed_ms,
    }))
}

// Library thumbnails are normally 400 px. A stale path or damaged cache entry
// must not turn a ten-thumbnail comparison into a full-resolution import.
const MAX_VLM_THUMB_BYTES: u64 = 2 * 1024 * 1024;

fn read_vlm_thumbnail(path: PathBuf) -> Option<Vec<u8>> {
    use std::io::{Cursor, Read};

    let mut raw = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(MAX_VLM_THUMB_BYTES + 1)
        .read_to_end(&mut raw)
        .ok()?;
    if raw.len() as u64 > MAX_VLM_THUMB_BYTES {
        return None;
    }

    let format = image::guess_format(&raw).ok()?;
    if !matches!(
        format,
        image::ImageFormat::Jpeg | image::ImageFormat::Png | image::ImageFormat::WebP
    ) {
        return None;
    }
    let mut reader = image::ImageReader::with_format(Cursor::new(&raw), format);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(1024);
    limits.max_image_height = Some(1024);
    limits.max_alloc = Some(16 << 20);
    reader.limits(limits);
    let img = reader.decode().ok()?;
    let rgb = if img.width() > 512 || img.height() > 512 {
        img.thumbnail(512, 512).into_rgb8()
    } else if format == image::ImageFormat::Jpeg && raw.len() <= 512 * 1024 {
        return Some(raw);
    } else {
        img.into_rgb8()
    };
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 80)
        .encode_image(&rgb)
        .ok()?;
    Some(out)
}

#[derive(Debug, Serialize)]
pub struct ChatWarmupResponse {
    pub active_chat_tier: ChatTier,
    pub loaded: bool,
    pub warming: bool,
}

/// An idle hint cannot stop another client’s active reply. A new turn supersedes it.
pub async fn release_chat(_auth: AuthSession, State(state): State<Arc<AppState>>) -> StatusCode {
    state.resources.left_chat();
    StatusCode::NO_CONTENT
}

/// Legacy endpoint is read-only, including for clients that still call it on mount.
pub async fn warmup_chat(
    _auth: AuthSession,
    State(state): State<Arc<AppState>>,
) -> Result<Json<ChatWarmupResponse>, AppError> {
    let active_tier = state
        .db
        .read(repo::ai::get_ai_index_state)
        .await?
        .active_chat_tier;
    let already_loaded = state.ai.pipeline().chat.is_loaded();
    Ok(Json(ChatWarmupResponse {
        active_chat_tier: active_tier,
        loaded: already_loaded,
        warming: state.ai.pipeline().chat.runtime_info().loading,
    }))
}

#[derive(serde::Deserialize)]
pub struct RuntimeQuery {
    #[serde(default)]
    pub details: bool,
    #[serde(default)]
    pub compact: bool,
}
pub async fn runtime(
    auth: AuthSession,
    State(state): State<Arc<AppState>>,
    Query(q): Query<RuntimeQuery>,
    headers: axum::http::HeaderMap,
) -> Result<Json<Value>, AppError> {
    let st = state.db.read(repo::ai::get_ai_index_state).await?;
    let policy = state.resources.policy.read().clone();
    let runtime = state.ai.pipeline().chat.runtime_info();
    let busy = state.resources.busy();
    let limited = state.resources.cold_start_limited(
        &state.hardware,
        st.active_chat_tier,
        false,
        runtime.pid.is_some(),
    );
    let automatic = state
        .resources
        .automatic
        .load(std::sync::atomic::Ordering::Acquire);
    let mode = if automatic {
        crate::ai::resources::Mode::Gaming
    } else {
        policy.mode
    };
    let phase = if runtime.loading {
        "loading"
    } else if busy {
        "working"
    } else if limited || state.resources.constrained() || st.active_chat_tier == ChatTier::Tier0 {
        "basic"
    } else if runtime.fallback && runtime.retry_after_secs != Some(0) {
        "fallback"
    } else if runtime.pid.is_some() {
        "ready"
    } else {
        "unloaded"
    };
    let mut result = json!({"active_chat_tier":st.active_chat_tier,"phase":phase,"mode":mode,"busy":busy,
        "memory_limited":limited,"pressure":state.resources.constrained() && !state.resources.gaming()});
    if busy
        && state
            .resources
            .reviewing(&auth.user.id, chat_request_id(&headers))
    {
        result["reviewing"] = json!(true);
    }
    if phase == "fallback" {
        if let Some(seconds) = runtime.retry_after_secs {
            result["retry_after_secs"] = json!(seconds);
        }
    }
    if auth.user.role.is_admin() {
        if limited && !busy {
            if let Some(layers) = state
                .resources
                .lighter_layers(&state.hardware, st.active_chat_tier)
            {
                result["lighter_layers"] = json!(layers);
            }
        }
        result["policy"] = json!(policy);
        result["automatic"] = json!(automatic);
        result["cpu_only"] = json!(runtime.cpu_only);
        // Chat and the tray don't need a filesystem inventory or a host
        // CPU sample. A cold chat has no child process to measure either.
        if q.compact && !q.details {
            let bytes = if runtime.pid.is_some() {
                tokio::task::spawn_blocking(move || state.process_usage().chat_bytes)
                    .await
                    .map_err(|e| AppError::internal(e.to_string()))?
            } else {
                0
            };
            result["chat_bytes"] = json!(bytes);
            return Ok(Json(result));
        }
        if q.details && !state.resources.gaming() {
            state
                .resources
                .gpu_requested
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        let host = state.clone();
        let (usage, analysis_available) = tokio::task::spawn_blocking(move || {
            let pipe = host.ai.pipeline();
            let available = if let Some(tier) = st.staging_vision_tier {
                pipe.vision.is_tier_available(tier)
            } else {
                pipe.vision.is_tier_available(st.active_vision_tier)
                    || pipe.faces.available()
                    || pipe.ocr.available()
            };
            (host.process_usage(), available)
        })
        .await
        .map_err(|e| AppError::internal(e.to_string()))?;
        let available = state
            .resources
            .available
            .load(std::sync::atomic::Ordering::Relaxed);
        if available > 0 {
            result["available_bytes"] = json!(available);
        }
        if let Some(gpu) = *state.resources.gpu.read() {
            result["gpu_bytes"] = json!(gpu.used);
            result["gpu_free"] = json!(gpu.free);
        }
        result["recommended"] = json!(state.resources.suggested_tier(&state.hardware));
        result["last_reply_ms"] = json!(state
            .resources
            .last_reply_ms
            .load(std::sync::atomic::Ordering::Relaxed));
        result["analysis_sessions"] = json!(state.ai.pipeline().ort.cached_session_count());
        result["paused"] = json!(st.paused);
        result["throttle"] = json!(state.throttle_rx.borrow().reason);
        result["auto_supported"] = json!(cfg!(windows));
        result["direct_load"] = json!(runtime.direct_load);
        result["buffered_load"] = json!(runtime.buffered_load);
        if q.details {
            if let Some(free) = truongphoto_core::process::available_commit_bytes() {
                result["commit_free"] = json!(free);
            }
        }
        result["visual"] = json!(runtime.visual);
        result["context"] = json!(runtime.context);
        result["activity"] = state.resources.activity.snapshot();
        result["analysis_available"] = json!(analysis_available);
        result["cpu_percent"] = json!(usage.cpu_percent);
        result["system_cpu_percent"] = json!(usage.system_cpu_percent);
        result["chat_cpu_percent"] = json!(usage.chat_cpu_percent);
        result["model"] = json!(runtime.model);
        result["ram_bytes"] = json!(usage.ram_bytes);
        result["chat_bytes"] = json!(usage.chat_bytes);
        result["idle_secs"] = json!(runtime.idle_secs);
    }
    Ok(Json(result))
}
pub async fn skip_review(
    auth: AuthSession,
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
) -> StatusCode {
    state.resources.skip_review(&auth.user.id, &id);
    StatusCode::NO_CONTENT
}

pub async fn stop(
    auth: AuthSession,
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
) -> StatusCode {
    state.resources.stop(Some((&auth.user.id, &id)));
    StatusCode::NO_CONTENT
}
pub(crate) async fn release(state: &Arc<AppState>, idle_only: bool) -> Result<(), AppError> {
    if !idle_only {
        state.resources.insights.expire(true);
        state.resources.search_pages.lock().clear();
        state.resources.pending_plan.lock().take();
    }
    if idle_only && state.resources.busy() {
        state.resources.defer_hidden_release();
        return Ok(());
    }
    state.resources.clear_hidden_release();
    if !idle_only {
        state
            .resources
            .release_epoch
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        state.resources.interrupt_analysis();
        state.resources.stop(None);
        state.resources.chat_summary.lock().take();
    }
    let st = state.clone();
    tokio::task::spawn_blocking(move || {
        st.resources
            .evict_chat(st.ai.pipeline(), std::time::Duration::ZERO);
        if idle_only {
            // Recent chat embeddings can still be younger than the regular
            // five-second analysis grace period. Leave reused sessions alone.
            st.resources.release_chat_text(st.ai.pipeline());
            // Do not tear down sessions being used by an indexing batch.
            let Ok(_batch) = st.ai.worker_lock.try_lock() else {
                return;
            };
            st.ai.release_idle_graphs();
            st.ai
                .pipeline()
                .ort
                .evict_idle_sessions(std::time::Duration::from_secs(5));
        } else {
            let _drained = st.resources.inference.write();
            st.ai.clear_runtime_caches();
            // Gaming can start and end between two monitor ticks. The
            // last sample can include both analysis sessions and chat.
            st.resources.invalidate_gpu_sample();
        }
    })
    .await
    .map_err(|e| AppError::internal(e.to_string()))?;
    Ok(())
}
#[derive(serde::Deserialize)]
pub struct Unload {
    #[serde(default)]
    pub hidden: bool,
}
pub async fn unload(
    RequireAdmin(_): RequireAdmin,
    State(state): State<Arc<AppState>>,
    Query(q): Query<Unload>,
) -> Result<StatusCode, AppError> {
    let host = state.clone();
    state
        .resources
        .configure(async move {
            if !q.hidden || host.resources.policy.read().release_on_hide {
                release(&host, q.hidden).await?;
            }
            Ok(StatusCode::NO_CONTENT)
        })
        .await
}
pub async fn set_resources(
    RequireAdmin(_): RequireAdmin,
    State(state): State<Arc<AppState>>,
    ApiJson(patch): ApiJson<serde_json::Map<String, Value>>,
) -> Result<Json<Policy>, AppError> {
    state
        .resources
        .configure(apply_resources(state.clone(), patch))
        .await
}

async fn apply_resources(
    state: Arc<AppState>,
    patch: serde_json::Map<String, Value>,
) -> Result<Json<Policy>, AppError> {
    let old = state.resources.policy.read().clone();
    let explicit = patch.contains_key("mode");
    // Tray and Settings can be open at the same time. Apply just the
    // changed fields under the lock so a stale window cannot reset limits.
    let mut merged = json!(old);
    for (field, value) in patch {
        merged[field] = value;
    }
    let policy: Policy = serde_json::from_value(merged)
        .map_err(|_| AppError::validation("Invalid resource settings."))?;
    if !policy.valid() {
        return Err(AppError::validation("Invalid resource settings."));
    }
    if policy == old && !explicit {
        return Ok(Json(old));
    }
    // A settings change in another window must not silently cancel a turn.
    // Explicit Gaming and Unload still interrupt work immediately.
    if !policy.gaming() && old.options(false) != policy.options(false) && state.resources.busy() {
        return Err(AppError::conflict(
            "Wait for the current reply to finish or stop it before changing chat settings.",
        ));
    }
    let stored = policy.clone();
    state
        .db
        .write(move |conn| repo::settings::set_setting(conn, KEY, &stored))
        .await?;
    *state.resources.policy.write() = policy.clone();
    if explicit || !policy.auto_gaming {
        if state
            .resources
            .automatic
            .swap(false, std::sync::atomic::Ordering::AcqRel)
            && policy.auto_gaming
        {
            state.resources.game.lock().dismiss();
        }
        if !policy.auto_gaming {
            *state.resources.game.lock() = Default::default();
        }
    }
    if !policy.auto_merge {
        state.ai.auto_merge.lock().1 = false;
    }
    if (!old.gaming() && policy.gaming()) || old.options(false) != policy.options(false) {
        release(&state, false).await?;
    }
    state.ai.notify_work();
    Ok(Json(policy))
}

pub async fn resolve_plan(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    ApiJson(plan): ApiJson<RouterPlan>,
) -> Result<Json<SearchRequest>, AppError> {
    let people = state
        .db
        .read(move |conn| repo::people::named_people(conn, &rbac.scope))
        .await?;
    let include = resolve_rbac_people(&plan.person_names, &people, &plan.person_choices);
    let exclude = resolve_rbac_people(&plan.exclude_person_names, &people, &plan.person_choices);
    for resolved in [&include, &exclude] {
        if !resolved.unmatched.is_empty() || !resolved.ambiguous.is_empty() {
            return Err(AppError::validation(
                "Choose a unique person by full name before opening Search.",
            ));
        }
    }
    Ok(Json(build_search_request_from_plan(
        &plan,
        include.person_ids,
        exclude.person_ids,
        60,
    )))
}

#[test]
fn cached_chat_details_require_a_current_snapshot_and_the_same_visibility() {
    use truongphoto_core::RbacScope;
    let allowed = RbacScope::RestrictedFolders(vec!["a".to_owned()]);
    let mut cached = CachedSummary {
        at: Instant::now(),
        generation: 42,
        scope: allowed.clone(),
        detail: ChatDetail::People,
        value: Default::default(),
    };
    assert!(cached.matches(42, &allowed));
    assert!(!cached.matches(43, &allowed));
    assert!(!cached.matches(42, &RbacScope::AdminAll));
    assert!(!cached.matches(42, &RbacScope::RestrictedFolders(vec!["b".to_owned()])));
    assert!(!cached.matches(42, &RbacScope::RestrictedFolders(vec![])));
    cached.scope = RbacScope::AdminAll;
    assert!(!cached.matches(42, &allowed));
}

#[test]
fn only_overview_prompts_scan_the_library() {
    for query in [
        "what trips or folders do i have?",
        "which folders are in my library?",
        "list folders in my library",
        "what years are in my library?",
        "show me my trips",
        "where have i been?",
    ] {
        assert!(
            library_detail(query, library_question(query), true).is_some(),
            "{query}"
        );
    }
    for query in [
        "show me my favorite photos from our beach trip last summer",
        "find photos in the hawaii trip folder",
        "what year has the most photos?",
        "find striped shirts",
        "show pictures of fireplaces",
        "how many photos from portland zoo?",
        "how many items and favorites are in my library?",
        "hello!",
    ] {
        assert!(
            library_detail(query, library_question(query), true).is_none(),
            "{query}"
        );
    }
}

#[test]
fn only_unqualified_library_facts_bypass_chat() {
    for (request, topic) in [
        ("hello!", LibraryQuestion::Welcome),
        ("what can you do?", LibraryQuestion::Welcome),
        ("thank you", LibraryQuestion::Thanks),
        ("what gear do i use?", LibraryQuestion::Gear),
        ("which camera do i use the most?", LibraryQuestion::Gear),
        (
            "which folders are in my library?",
            LibraryQuestion::Overview(ChatDetail::Collections),
        ),
        (
            "who is in my photos?",
            LibraryQuestion::Overview(ChatDetail::People),
        ),
        (
            "list people in my library",
            LibraryQuestion::Overview(ChatDetail::People),
        ),
        (
            "what's in my library?",
            LibraryQuestion::Overview(ChatDetail::Full),
        ),
    ] {
        assert_eq!(library_question(request), Some(topic), "{request}");
        let direct = library_detail(request, Some(topic), true);
        let model = library_detail(request, Some(topic), false);
        if let LibraryQuestion::Overview(detail) = topic {
            assert_eq!(direct, Some(detail), "{request}");
            assert_eq!(model, Some(ChatDetail::Full), "{request}");
        } else {
            assert_eq!(direct, None, "{request}");
            assert_eq!(model, None, "{request}");
        }
    }
    for request in [
        "who is in my photos from portland?",
        "which lens do i use the most in winter?",
        "what cameras do i use for portraits?",
        "list folders in my library without videos",
        "what can you do with photos of dogs?",
    ] {
        assert_eq!(library_question(request), None, "{request}");
    }
}

#[test]
fn direct_photo_picks_reset_the_search_without_swallowing_a_subject() {
    for prompt in [
        "show me my best photos",
        "show my best pictures!",
        "my best shots",
        "show me highlights from my photos",
    ] {
        let plan = library_top_picks(prompt).unwrap();
        assert!(plan.clear_prior_filters);
        assert_eq!(plan.sort_by.as_deref(), Some("best"));
        assert_eq!(plan.exclude_kind, Some(truongphoto_core::AssetKind::Video));
        assert!(plan.semantic_query.is_none());
        assert!(should_trigger_vlm_rerank(prompt, &plan));
    }
    for prompt in [
        "show me my best photos from hawaii",
        "show my best photos of morgan",
        "show me my best photos without people",
        "my best shots of sunsets",
        "the best of those",
        "show my favorites",
    ] {
        assert!(library_top_picks(prompt).is_none(), "{prompt}");
    }
}

#[test]
fn exact_library_totals_leave_filtered_questions_for_search() {
    for q in [
        "how many items and favorites are in my library?",
        "how many files do i have in total?",
        "how many items are in the library?",
    ] {
        assert_eq!(library_question(q), Some(LibraryQuestion::Totals), "{q}");
    }
    for q in [
        "how many items in portland do i have?",
        "how many files do i have in october?",
        "how many of these items are in my library?",
        "how many favorite videos do i have?",
        "how many items?",
        "what year has the most photos of morgan?",
        "which month had the most videos in 2024?",
    ] {
        assert_eq!(library_question(q), None, "{q}");
    }
    let mut summary = repo::search::LibraryChatSummary {
        total_assets: 1,
        ..Default::default()
    };
    assert_eq!(
        library_totals(&summary, false),
        "Your library has 1 item and 0 favorites."
    );
    summary.favorite_count = 1;
    assert_eq!(
        library_totals(&summary, false),
        "Your library has 1 item and 1 favorite."
    );
}

#[test]
fn exact_calendar_and_media_answers() {
    for question in [
        "how many photos do i have?",
        "how many videos are in my library?",
        "how many photos and videos do i have in total?",
    ] {
        assert_eq!(
            library_question(question),
            Some(LibraryQuestion::MediaTotals)
        );
    }
    let summary = repo::search::LibraryChatSummary {
        total_assets: 4,
        kind_counts: vec![
            ("live_photo".into(), 1),
            ("photo".into(), 2),
            ("video".into(), 1),
        ],
        ..Default::default()
    };
    assert_eq!(
        library_totals(&summary, true),
        "Your library has 3 photos and 1 video."
    );
    assert_eq!(
        library_question("what year has the most photos?"),
        Some(LibraryQuestion::Peak(
            CalendarPeriod::Year,
            ChatMedia::Photos
        ))
    );
    assert_eq!(
        library_question("which month did i take the most videos?"),
        Some(LibraryQuestion::Peak(
            CalendarPeriod::Month,
            ChatMedia::Videos
        ))
    );
    assert_eq!(
        peak_reply(ChatMedia::Videos, None),
        "I found no videos with a capture date in your library."
    );
    assert_eq!(
        peak_reply(
            ChatMedia::Photos,
            Some(PeakPeriod {
                label: "2008".into(),
                count: 21,
                tied: true
            })
        ),
        "2008 tied for the most photos (21)."
    );
}

#[cfg(test)]
mod visual_thumbnail_tests {
    use super::{read_vlm_thumbnail, MAX_VLM_THUMB_BYTES};
    use image::{ImageFormat, RgbImage};

    #[test]
    fn only_small_decodable_thumbnails_reach_the_visual_pass() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("cached");
        assert!(read_vlm_thumbnail(file.clone()).is_none());
        std::fs::write(&file, [0xff, 0xd8, 0xff]).unwrap();
        assert!(read_vlm_thumbnail(file.clone()).is_none());
        for (width, height) in [(1025, 5), (5, 1025)] {
            RgbImage::new(width, height)
                .save_with_format(&file, ImageFormat::Png)
                .unwrap();
            assert!(read_vlm_thumbnail(file.clone()).is_none());
        }
        RgbImage::new(640, 320)
            .save_with_format(&file, ImageFormat::Png)
            .unwrap();
        let jpeg = read_vlm_thumbnail(file.clone()).unwrap();
        assert_eq!(image::guess_format(&jpeg).unwrap(), ImageFormat::Jpeg);
        assert_eq!(
            image::load_from_memory(&jpeg)
                .unwrap()
                .into_rgb8()
                .dimensions(),
            (512, 256)
        );
        std::fs::write(&file, &jpeg).unwrap();
        assert_eq!(read_vlm_thumbnail(file.clone()).unwrap(), jpeg);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&file)
            .unwrap()
            .set_len(MAX_VLM_THUMB_BYTES + 1)
            .unwrap();
        assert!(read_vlm_thumbnail(file).is_none());
    }
}
