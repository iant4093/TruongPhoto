//! Conditional responses for large library lists (timeline index, placeholders, people,
//! On This Day). Their content only changes when the database does, so a client that already
//! has the current copy gets `304 Not Modified` instead of megabytes of JSON again.

use crate::state::AppState;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Serialize;
use std::hash::{Hash, Hasher};
use std::sync::LazyLock;

/// Differs per server start: the write counter restarts at 0, so tags from before a restart
/// must never match.
static BOOT_ID: LazyLock<u64> = LazyLock::new(|| {
    let mut bytes = [0u8; 8];
    if getrandom::fill(&mut bytes).is_err() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        return nanos as u64;
    }
    u64::from_le_bytes(bytes)
});

/// A tag for "this user's view of `what` at the current database version". Read it BEFORE
/// querying: a write landing mid-query then just makes the next request fetch again.
pub(crate) fn library_etag(state: &AppState, user_id: &str, what: &str, query: &str) -> String {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    user_id.hash(&mut h);
    what.hash(&mut h);
    query.hash(&mut h);
    format!(
        "\"{:x}-{:x}-{:x}\"",
        *BOOT_ID,
        state.db.write_generation(),
        h.finish()
    )
}

/// Whether the client already holds the response tagged `etag`.
pub(crate) fn is_fresh(headers: &HeaderMap, etag: &str) -> bool {
    headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(',').any(|t| t.trim() == etag))
}

/// `304 Not Modified` for a client whose copy is current.
pub(crate) fn not_modified(etag: &str) -> Response {
    let mut resp = StatusCode::NOT_MODIFIED.into_response();
    set_headers(resp.headers_mut(), etag);
    resp
}

/// A JSON body tagged with `etag`; browsers keep it and revalidate on the next request.
pub(crate) fn tagged_json<T: Serialize>(body: T, etag: &str) -> Response {
    let mut resp = Json(body).into_response();
    set_headers(resp.headers_mut(), etag);
    resp
}

fn set_headers(headers: &mut HeaderMap, etag: &str) {
    if let Ok(v) = HeaderValue::from_str(etag) {
        headers.insert(header::ETAG, v);
    }
    // Always ask the server first (private: never shared by a proxy between users).
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-cache"),
    );
    headers.insert(header::VARY, HeaderValue::from_static("Cookie"));
}
