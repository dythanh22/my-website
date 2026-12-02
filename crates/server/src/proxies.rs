use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use std::sync::Arc;
use std::time::Duration;

use crate::AppState;
use crate::catalogs::{is_valid_file_id, is_valid_record_id, normalize_cover_text};
use crate::db::{find_tool_by_public_ids, get_media_by_sha256, list_books};

const COVER_CACHE: &str =
    "public, max-age=604800, s-maxage=2592000, stale-while-revalidate=31536000";
const COVER_MISSING_CACHE: &str = "public, max-age=3600, s-maxage=3600";
const ICON_CACHE: &str =
    "public, max-age=604800, s-maxage=2592000, stale-while-revalidate=31536000";
const ICON_MISSING_CACHE: &str = "public, max-age=300, s-maxage=300";

const BOOK_COVER_FETCHABLE_HOSTS: &[&str] = &[
    "v5.airtableusercontent.com",
    "dl.airtable.com",
    "covers.openlibrary.org",
];

const TOOL_ICON_FETCHABLE_HOSTS: &[&str] = &["v5.airtableusercontent.com", "dl.airtable.com"];

const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_REDIRECTS: usize = 5;

#[derive(Debug, Deserialize)]
pub struct BookCoverQuery {
    pub title: Option<String>,
    pub author: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ToolIconQuery {
    pub record: Option<String>,
    pub file: Option<String>,
}

fn is_allowed_host(raw_url: &str, allowlist: &[&str], allow_loopback: bool) -> bool {
    let Ok(parsed) = url::Url::parse(raw_url) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    if allow_loopback && parsed.scheme() == "http" && (host == "127.0.0.1" || host == "localhost") {
        return true;
    }
    parsed.scheme() == "https" && allowlist.contains(&host)
}

async fn read_local_media_response(
    state: &AppState,
    sha256: &str,
    cache_control: &'static str,
) -> Option<Response> {
    let asset = get_media_by_sha256(&state.pool, sha256).await.ok()??;
    if !asset.mime_type.starts_with("image/") {
        return None;
    }
    let full_path = state.config.media_dir.join(&asset.storage_path);
    let bytes = tokio::fs::read(&full_path).await.ok()?;
    let mut res = Response::new(Body::from(bytes));
    if let Ok(ct) = HeaderValue::from_str(&asset.mime_type) {
        res.headers_mut().insert(header::CONTENT_TYPE, ct);
    }
    res.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(cache_control),
    );
    Some(res)
}

/// Fetches an upstream image while validating host allowlist on BOTH the initial URL
/// AND every redirect target (requires `reqwest::redirect::Policy::none()` on `client`).
async fn fetch_upstream_image(
    client: &reqwest::Client,
    initial_url: &str,
    allowlist: &[&str],
    allow_loopback: bool,
    cache_control: &'static str,
) -> Option<Response> {
    let mut current_url = url::Url::parse(initial_url).ok()?;

    for _ in 0..=MAX_REDIRECTS {
        if !is_allowed_host(current_url.as_str(), allowlist, allow_loopback) {
            return None;
        }

        let upstream = client
            .get(current_url.clone())
            .timeout(UPSTREAM_TIMEOUT)
            .send()
            .await
            .ok()?;

        if upstream.status().is_redirection() {
            let loc = upstream.headers().get(header::LOCATION)?.to_str().ok()?;
            current_url = current_url.join(loc).ok()?;
            continue;
        }

        if !upstream.status().is_success() {
            return None;
        }
        let content_type = upstream
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.split(';').next())
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        if !content_type.starts_with("image/") {
            return None;
        }
        let bytes = upstream.bytes().await.ok()?;
        if bytes.is_empty() {
            return None;
        }
        let mut res = Response::new(Body::from(bytes));
        if let Ok(ct) = HeaderValue::from_str(&content_type) {
            res.headers_mut().insert(header::CONTENT_TYPE, ct);
        }
        res.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static(cache_control),
        );
        return Some(res);
    }

    None
}

async fn openlibrary_cover_url(
    client: &reqwest::Client,
    base_url: &str,
    title: &str,
    author: &str,
) -> Option<String> {
    let mut url =
        url::Url::parse(&format!("{}/search.json", base_url.trim_end_matches('/'))).ok()?;
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("title", title);
        if !author.is_empty() {
            pairs.append_pair("author", author);
        }
        pairs.append_pair("limit", "3");
    }
    let resp = client
        .get(url)
        .timeout(UPSTREAM_TIMEOUT)
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let payload: serde_json::Value = resp.json().await.ok()?;
    let docs = payload.get("docs")?.as_array()?;
    for doc in docs {
        if let Some(cover_i) = doc.get("cover_i").and_then(|v| v.as_i64()) {
            if base_url.starts_with("http://127.0.0.1") || base_url.starts_with("http://localhost")
            {
                return Some(format!(
                    "{}/b/id/{cover_i}-L.jpg",
                    base_url.trim_end_matches('/')
                ));
            }
            return Some(format!(
                "https://covers.openlibrary.org/b/id/{cover_i}-L.jpg"
            ));
        }
    }
    None
}

fn bad_request_no_store() -> Response {
    let mut res = StatusCode::BAD_REQUEST.into_response();
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

fn not_found_cached(cache_control: &'static str) -> Response {
    let mut res = StatusCode::NOT_FOUND.into_response();
    res.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(cache_control),
    );
    res
}

pub async fn book_cover_handler(
    State(state): State<Arc<AppState>>,
    Query(query): Query<BookCoverQuery>,
) -> Response {
    let title = query.title.unwrap_or_default().trim().to_string();
    let author = query.author.unwrap_or_default().trim().to_string();

    if title.is_empty() || title.chars().count() > 300 || author.chars().count() > 300 {
        return bad_request_no_store();
    }

    // Step 1: Match in local SQLite books catalog (exact title+author, else unique title match)
    let norm_title = normalize_cover_text(&title);
    let norm_author = normalize_cover_text(&author);

    if let Ok(books) = list_books(&state.pool).await {
        let matched = books
            .iter()
            .find(|b| {
                (b.cover_media_sha256.is_some() || b.external_cover_url.is_some())
                    && normalize_cover_text(&b.title) == norm_title
                    && normalize_cover_text(&b.author) == norm_author
            })
            .or_else(|| {
                let same_title: Vec<_> = books
                    .iter()
                    .filter(|b| {
                        (b.cover_media_sha256.is_some() || b.external_cover_url.is_some())
                            && normalize_cover_text(&b.title) == norm_title
                    })
                    .collect();
                if same_title.len() == 1 {
                    Some(same_title[0])
                } else {
                    None
                }
            });

        if let Some(book) = matched {
            if let Some(sha) = &book.cover_media_sha256
                && let Some(res) = read_local_media_response(&state, sha, COVER_CACHE).await
            {
                return res;
            }
            if let Some(ext_url) = &book.external_cover_url
                && let Some(res) = fetch_upstream_image(
                    &state.http_client,
                    ext_url,
                    BOOK_COVER_FETCHABLE_HOSTS,
                    state.config.allow_loopback_upstream,
                    COVER_CACHE,
                )
                .await
            {
                return res;
            }
        }
    }

    // Step 2: Optional Open Library fallback (active when OPENLIBRARY_BASE_URL is configured)
    if let Some(ol_base) = &state.config.openlibrary_base_url
        && let Some(cover_url) =
            openlibrary_cover_url(&state.http_client, ol_base, &title, &author).await
        && let Some(res) = fetch_upstream_image(
            &state.http_client,
            &cover_url,
            BOOK_COVER_FETCHABLE_HOSTS,
            state.config.allow_loopback_upstream,
            COVER_CACHE,
        )
        .await
    {
        return res;
    }

    not_found_cached(COVER_MISSING_CACHE)
}

pub async fn tool_icon_handler(
    State(state): State<Arc<AppState>>,
    Query(query): Query<ToolIconQuery>,
) -> Response {
    let record = query.record.unwrap_or_default();
    let file = query.file.unwrap_or_default();

    if !is_valid_record_id(&record) || !is_valid_file_id(&file) {
        return bad_request_no_store();
    }

    // Unknown (record, file) pairs stop right at SQLite lookup and never touch upstream.
    let tool = match find_tool_by_public_ids(&state.pool, &record, &file).await {
        Ok(Some(row)) => row,
        Ok(None) => return not_found_cached(ICON_MISSING_CACHE),
        Err(err) => {
            tracing::error!(record = %record, file = %file, error = %err, "DB error in /api/tool-icon");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    if let Some(sha) = &tool.icon_media_sha256
        && let Some(res) = read_local_media_response(&state, sha, ICON_CACHE).await
    {
        return res;
    }

    if let Some(ext_url) = &tool.external_icon_url
        && is_allowed_host(
            ext_url,
            TOOL_ICON_FETCHABLE_HOSTS,
            state.config.allow_loopback_upstream,
        )
    {
        if let Some(res) = fetch_upstream_image(
            &state.http_client,
            ext_url,
            TOOL_ICON_FETCHABLE_HOSTS,
            state.config.allow_loopback_upstream,
            ICON_CACHE,
        )
        .await
        {
            return res;
        }
        // Single refresh attempt when a cached signed URL expired:
        // If a refresh resolver is registered on AppState (e.g., adapter/mock), invoke once.
        if let Some(refresher) = &state.tool_icon_refresher
            && let Some(fresh_url) = refresher(&record, &file).await
            && fresh_url != *ext_url
            && let Some(res) = fetch_upstream_image(
                &state.http_client,
                &fresh_url,
                TOOL_ICON_FETCHABLE_HOSTS,
                state.config.allow_loopback_upstream,
                ICON_CACHE,
            )
            .await
        {
            return res;
        }
    }

    not_found_cached(ICON_MISSING_CACHE)
}
