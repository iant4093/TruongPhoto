use crate::error::AppError;
use axum::{
    body::Body,
    http::{header, Method, Request, StatusCode},
    response::{IntoResponse, Response},
};
use rust_embed::{EmbeddedFile, RustEmbed};
use std::borrow::Cow;

#[derive(RustEmbed)]
#[folder = "../../dist"]
struct SpaAssets;

/// JSON 404 fallback for unmatched `/api/*` routes.
pub async fn api_not_found() -> AppError {
    AppError::not_found("API endpoint not found")
}

/// Embedded static asset and SPA history fallback handler for non-`/api` routes.
pub async fn spa_fallback(req: Request<Body>) -> Response {
    let method = req.method();
    if method != Method::GET && method != Method::HEAD {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }

    let raw_path = req.uri().path().trim_start_matches('/');
    if raw_path == "api" || raw_path.starts_with("api/") {
        return api_not_found().await.into_response();
    }

    let asset_path = if raw_path.is_empty() {
        "index.html"
    } else {
        raw_path
    };

    if let Some(content) = SpaAssets::get(asset_path) {
        return build_asset_response(asset_path, content, &req);
    }

    // SPA client-side routes (extensionless paths like `/timeline`, `/settings`) serve `index.html`.
    let last_segment = asset_path.rsplit('/').next().unwrap_or(asset_path);
    if !last_segment.contains('.') {
        if let Some(index) = SpaAssets::get("index.html") {
            return build_asset_response("index.html", index, &req);
        }
    }

    StatusCode::NOT_FOUND.into_response()
}

// Proxies can compress the response differently, but each representation
// comes from the same embedded asset. Use a weak validator for GET and HEAD.
fn build_asset_response(path: &str, asset: EmbeddedFile, req: &Request<Body>) -> Response {
    static_response(path, asset.data, asset.metadata.sha256_hash(), req)
}

fn static_response(
    path: &str,
    data: Cow<'static, [u8]>,
    hash: [u8; 32],
    req: &Request<Body>,
) -> Response {
    let mime = mime_guess::from_path(path).first_or_octet_stream();
    let content_type = if mime == mime_guess::mime::TEXT_HTML {
        "text/html; charset=utf-8".to_string()
    } else {
        mime.as_ref().to_string()
    };

    let cache_control = if path.starts_with("assets/") {
        "public, max-age=31536000, immutable"
    } else if path.ends_with(".html") {
        "no-cache"
    } else {
        "public, max-age=3600"
    };

    let tag = format!("\"{}\"", hex::encode(hash));
    let unchanged = req
        .headers()
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|h| h.to_str().ok())
        .flat_map(|list| list.split(','))
        .any(|item| {
            let item = item.trim();
            item == "*" || item.strip_prefix("W/").unwrap_or(item) == tag
        });
    let response = Response::builder()
        .header(header::CACHE_CONTROL, cache_control)
        .header(header::ETAG, format!("W/{tag}"));
    if unchanged {
        return response
            .status(StatusCode::NOT_MODIFIED)
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }

    let len = data.len();
    let body = if req.method() == Method::HEAD {
        Body::empty()
    } else {
        // Borrow static release bytes all the way into the response body.
        match data {
            Cow::Borrowed(bytes) => Body::from(bytes),
            Cow::Owned(bytes) => Body::from(bytes),
        }
    };
    response
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_LENGTH, len)
        .body(body)
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;

    #[tokio::test]
    async fn page_revalidation_serves_the_new_version_and_never_sends_a_body_for_head() {
        let html: &'static [u8] = b"<main>new</main>";
        let respond =
            |req: &Request<Body>| static_response("index.html", Cow::Borrowed(html), [42; 32], req);
        let first = Request::builder()
            .header(header::IF_NONE_MATCH, r#"W/"old""#)
            .body(Body::empty())
            .unwrap();
        let page = respond(&first);
        assert_eq!(page.status(), StatusCode::OK);
        assert_eq!(page.headers()[header::CACHE_CONTROL], "no-cache");
        let etag = page.headers()[header::ETAG].to_str().unwrap().to_owned();
        let bytes = to_bytes(page.into_body(), 64).await.unwrap();
        assert_eq!(bytes.as_ref(), html);
        let repeat = Request::builder()
            .header(header::IF_NONE_MATCH, format!("\"old\", {etag}"))
            .body(Body::empty())
            .unwrap();
        let cached = respond(&repeat);
        assert_eq!(cached.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(cached.headers()[header::ETAG], etag);
        assert!(to_bytes(cached.into_body(), 0).await.unwrap().is_empty());
        let head = Request::builder()
            .method(Method::HEAD)
            .body(Body::empty())
            .unwrap();
        let reply = respond(&head);
        assert_eq!(
            reply.headers()[header::CONTENT_LENGTH],
            bytes.len().to_string()
        );
        assert!(to_bytes(reply.into_body(), 0).await.unwrap().is_empty());
    }
}
