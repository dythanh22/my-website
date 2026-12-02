use axum::body::Body;
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use subtle::ConstantTimeEq;

use crate::AppState;
use crate::feeds::refresh_rss_cache;
use crate::og::clear_og_cache_dir;
use crate::rate_limit::resolve_client_ip;

const MAX_REVALIDATE_BODY_BYTES: usize = 8_192;
const MAX_PATHS: usize = 50;
const REVALIDATE_LIMIT: usize = 30;
const REVALIDATE_WINDOW: Duration = Duration::from_secs(60);

pub const CONTENT_CACHE_TAGS: &[&str] = &[
    "content",
    "content-blog",
    "content-pages",
    "content-books",
    "content-photos",
    "content-tools",
    "content-newsletters",
    "content-bookmarks",
];

pub const CONTENT_INDEX_PATHS: &[&str] = &[
    "/",
    "/blog",
    "/books",
    "/photos",
    "/tools",
    "/newsletter",
    "/bookmarks",
    "/sitemap.xml",
    "/rss.xml",
];

pub const CONTENT_DYNAMIC_PATHS: &[&str] = &["/blog/[slug]", "/[slug]"];

fn json_no_store(status: StatusCode, body: Value) -> Response {
    let mut res = (status, axum::Json(body)).into_response();
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

pub fn secrets_match(provided: Option<&str>, expected: Option<&str>) -> bool {
    let (Some(prov), Some(exp)) = (provided, expected) else {
        return false;
    };
    if prov.is_empty() || exp.is_empty() {
        return false;
    }
    let a = Sha256::digest(prov.as_bytes());
    let b = Sha256::digest(exp.as_bytes());
    bool::from(a.as_slice().ct_eq(b.as_slice()))
}

pub fn extract_revalidate_secret(headers: &HeaderMap) -> Option<String> {
    if let Some(val) = headers
        .get("x-revalidate-secret")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(val.to_string());
    }

    let auth = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let trimmed = auth.trim();
    if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("bearer ") {
        let token = trimmed[7..].trim();
        if !token.is_empty() && !token.contains(char::is_whitespace) {
            return Some(token.to_string());
        }
    }
    None
}

pub fn is_safe_revalidate_path(path: &str) -> bool {
    if path.is_empty() || path.len() > 200 {
        return false;
    }
    if !path.starts_with('/')
        || path.starts_with("//")
        || path.contains('\\')
        || path.contains("..")
        || path.contains('?')
        || path.contains('#')
        || path.contains(' ')
    {
        return false;
    }
    path.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || matches!(b, b'/' | b'-' | b'.' | b'_' | b'~' | b'%' | b'[' | b']')
    })
}

struct RevalidatePlan {
    tags: Vec<String>,
    paths: Vec<String>,
    custom_paths: Vec<String>,
}

fn default_plan() -> RevalidatePlan {
    let mut paths: Vec<String> = CONTENT_INDEX_PATHS.iter().map(|s| (*s).into()).collect();
    paths.extend(CONTENT_DYNAMIC_PATHS.iter().map(|s| (*s).into()));
    RevalidatePlan {
        tags: CONTENT_CACHE_TAGS.iter().map(|s| (*s).into()).collect(),
        paths,
        custom_paths: Vec::new(),
    }
}

fn parse_plan(raw_bytes: &[u8]) -> Result<RevalidatePlan, StatusCode> {
    let text = std::str::from_utf8(raw_bytes).map_err(|_| StatusCode::BAD_REQUEST)?;
    if text.trim().is_empty() {
        return Ok(default_plan());
    }

    let payload: Value = serde_json::from_str(text).map_err(|_| StatusCode::BAD_REQUEST)?;
    if payload.is_null() {
        return Ok(default_plan());
    }
    let Some(obj) = payload.as_object() else {
        return Err(StatusCode::BAD_REQUEST);
    };

    let allowed_tags: HashSet<&str> = CONTENT_CACHE_TAGS.iter().copied().collect();
    let tags = if let Some(val) = obj.get("tags") {
        let arr = val.as_array().ok_or(StatusCode::BAD_REQUEST)?;
        if arr.is_empty() {
            return Err(StatusCode::BAD_REQUEST);
        }
        let mut dedup = Vec::new();
        let mut seen = HashSet::new();
        for item in arr {
            let s = item.as_str().ok_or(StatusCode::BAD_REQUEST)?;
            if !allowed_tags.contains(s) {
                return Err(StatusCode::BAD_REQUEST);
            }
            if seen.insert(s) {
                dedup.push(s.to_string());
            }
        }
        dedup
    } else {
        CONTENT_CACHE_TAGS.iter().map(|s| (*s).into()).collect()
    };

    let mut custom_paths: Vec<String> = Vec::new();
    let mut index_paths: Vec<String> = CONTENT_INDEX_PATHS.iter().map(|s| (*s).into()).collect();
    if let Some(val) = obj.get("paths") {
        let arr = val.as_array().ok_or(StatusCode::BAD_REQUEST)?;
        if arr.len() > MAX_PATHS {
            return Err(StatusCode::BAD_REQUEST);
        }
        let mut seen: HashSet<String> = index_paths.iter().cloned().collect();
        for item in arr {
            let s = item.as_str().ok_or(StatusCode::BAD_REQUEST)?;
            if !is_safe_revalidate_path(s) {
                return Err(StatusCode::BAD_REQUEST);
            }
            custom_paths.push(s.to_string());
            if seen.insert(s.to_string()) {
                index_paths.push(s.to_string());
            }
        }
    }
    index_paths.extend(CONTENT_DYNAMIC_PATHS.iter().map(|s| (*s).into()));

    Ok(RevalidatePlan {
        tags,
        paths: index_paths,
        custom_paths,
    })
}

pub async fn revalidate_handler(
    State(state): State<Arc<AppState>>,
    req: axum::http::Request<Body>,
) -> Response {
    // 1. Rate limit BEFORE authentication (30 req / min per real IP via trusted proxy rules)
    let peer_ip = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0.ip());
    let client_ip = resolve_client_ip(peer_ip, req.headers(), &state.config.trusted_proxy_cidrs);
    if !state.rate_limiter.allow(
        "revalidate",
        &client_ip,
        REVALIDATE_LIMIT,
        REVALIDATE_WINDOW,
    ) {
        return json_no_store(
            StatusCode::TOO_MANY_REQUESTS,
            json!({ "revalidated": false }),
        );
    }

    // 2. Constant-time secret check BEFORE reading body
    let headers = req.headers();
    let provided = extract_revalidate_secret(headers);
    if !secrets_match(
        provided.as_deref(),
        state.config.revalidate_secret.as_deref(),
    ) {
        return json_no_store(StatusCode::UNAUTHORIZED, json!({ "revalidated": false }));
    }

    // 3. Enforce actual byte limit (8 KiB), both Content-Length and streaming body
    if let Some(len) = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<usize>().ok())
        && len > MAX_REVALIDATE_BODY_BYTES
    {
        return json_no_store(
            StatusCode::PAYLOAD_TOO_LARGE,
            json!({ "revalidated": false }),
        );
    }

    let bytes = match axum::body::to_bytes(req.into_body(), MAX_REVALIDATE_BODY_BYTES).await {
        Ok(b) => b,
        Err(_) => {
            return json_no_store(
                StatusCode::PAYLOAD_TOO_LARGE,
                json!({ "revalidated": false }),
            );
        }
    };

    // 4. Parse & validate plan
    let plan = match parse_plan(&bytes) {
        Ok(p) => p,
        Err(status) => return json_no_store(status, json!({ "revalidated": false })),
    };

    // 5. Scope derived-cache refresh by tags/paths; never drop last-good RSS on DB error
    let touches_blog = plan
        .tags
        .iter()
        .any(|t| t == "content" || t == "content-blog")
        || plan
            .custom_paths
            .iter()
            .any(|p| p == "/rss.xml" || p == "/blog" || p.starts_with("/blog/"));

    if touches_blog {
        // Rebuild RSS only if SQLite succeeds; keep previous last-good RSS intact otherwise.
        if let Err(err) = refresh_rss_cache(&state).await {
            tracing::warn!(error = %err, "Revalidate kept previous last-good RSS after DB error");
        }
        clear_og_cache_dir(&state.config.og_cache_dir);
    }

    json_no_store(
        StatusCode::OK,
        json!({
            "revalidated": true,
            "tags": plan.tags,
            "paths": plan.paths,
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_matching_requires_non_empty_and_exact_match() {
        assert!(secrets_match(Some("top-secret"), Some("top-secret")));
        assert!(!secrets_match(Some("wrong"), Some("top-secret")));
        assert!(!secrets_match(None, Some("top-secret")));
        assert!(!secrets_match(Some("top-secret"), None));
    }

    #[test]
    fn path_validation_rejects_traversal_and_queries() {
        assert!(is_safe_revalidate_path("/blog/my-post"));
        assert!(!is_safe_revalidate_path("//evil.com"));
        assert!(!is_safe_revalidate_path("/blog/../etc"));
        assert!(!is_safe_revalidate_path("/blog?x=1"));
        assert!(!is_safe_revalidate_path("/blog#frag"));
    }
}
