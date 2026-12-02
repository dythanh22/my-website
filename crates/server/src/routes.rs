use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::env;
use std::sync::Arc;
use tera::Context;
use tokio::fs;

use crate::AppState;
use crate::catalogs::{
    TOOL_PLATFORM_TABS, group_photos_by_trip, group_tools_by_tabs, map_bookmarks, partition_books,
};
use crate::content::{ContentBlock, extract_fallback_description, extract_youtube_id};
use crate::db::{
    ContentRow, PostSummaryRow, get_media_by_sha256, get_published_page_by_slug,
    get_published_post_by_slug, list_books, list_important_bookmarks, list_photos,
    list_published_post_summaries, list_tools,
};
use crate::security::serialize_json_ld;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ExperienceFile {
    pub experience: Vec<ExperienceEntry>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ExperienceEntry {
    pub company: String,
    pub logo: String,
    pub role: String,
    pub date: String,
    pub description: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct InterestsFile {
    pub like: Vec<String>,
    pub dislike: Vec<String>,
}

#[derive(Debug, Serialize)]
struct PostCardView {
    id: String,
    slug: String,
    title: String,
    published_at: String,
    published_relative: String,
    read_url: String,
}

pub fn reference_now_utc() -> DateTime<Utc> {
    env::var("SITE_NOW_UTC")
        .or_else(|_| env::var("M0_FROZEN_CLOCK_UTC"))
        .ok()
        .and_then(|raw| DateTime::parse_from_rfc3339(&raw).ok())
        .map(|dt| dt.with_timezone(&Utc))
        .unwrap_or_else(Utc::now)
}

/// Formats relative time matching `timeago.js` (`en_US`) thresholds.
/// Accepts both RFC 3339 timestamps and date-only `YYYY-MM-DD` strings.
pub fn format_timeago(iso: Option<&str>, now: DateTime<Utc>) -> String {
    let Some(raw) = iso else {
        return String::new();
    };
    let parsed_utc = if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        dt.with_timezone(&Utc)
    } else if let Ok(d) = NaiveDate::parse_from_str(raw, "%Y-%m-%d")
        && let Some(dt) = d.and_hms_opt(0, 0, 0)
    {
        dt.and_utc()
    } else {
        return raw.chars().take(10).collect();
    };
    let diff = now.signed_duration_since(parsed_utc).num_seconds();
    if diff < 10 {
        return "just now".to_string();
    }
    let units: &[(i64, &str, &str)] = &[
        (60, "1 minute ago", "minutes ago"),
        (3600, "1 hour ago", "hours ago"),
        (86_400, "1 day ago", "days ago"),
        (604_800, "1 week ago", "weeks ago"),
        (2_592_000, "1 month ago", "months ago"),
        (31_536_000, "1 year ago", "years ago"),
    ];
    if diff < 60 {
        return format!("{diff} seconds ago");
    }
    for (idx, &(secs, singular, plural)) in units.iter().enumerate() {
        let next_secs = units.get(idx + 1).map(|u| u.0).unwrap_or(i64::MAX);
        if diff < next_secs {
            let val = diff / secs;
            return if val <= 1 {
                singular.to_string()
            } else {
                format!("{val} {plural}")
            };
        }
    }
    raw.chars().take(10).collect()
}

fn to_post_card(row: &PostSummaryRow, now: DateTime<Utc>) -> PostCardView {
    PostCardView {
        id: row.id.clone(),
        slug: row.slug.clone(),
        title: row.title.clone(),
        published_at: row.published_at.clone().unwrap_or_default(),
        published_relative: format_timeago(row.published_at.as_deref(), now),
        read_url: format!("/blog/{}", row.slug),
    }
}

pub fn base_context(state: &AppState, active_path: &str) -> Context {
    let mut ctx = Context::new();
    ctx.insert("site_name", &state.profile.site_name);
    ctx.insert("site_url", &state.config.site_url);
    ctx.insert("profile", &state.profile);
    ctx.insert("features", &state.profile.features);
    ctx.insert("active_path", active_path);
    ctx.insert("has_privacy_page", &false);
    ctx.insert("robots", "");
    ctx.insert("json_ld", "");
    ctx.insert("og_type", "website");
    ctx.insert(
        "og_image",
        &state.config.absolute_url("/static/images/banner.jpg"),
    );
    ctx
}

async fn public_context(state: &AppState, active_path: &str) -> Context {
    let mut ctx = base_context(state, active_path);
    let has_privacy_page = match sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM contents WHERE kind = 'page' AND slug = 'privacy' AND status = 'published')",
    )
    .fetch_one(&state.pool)
    .await
    {
        Ok(exists) => exists,
        Err(err) => {
            tracing::error!(error = %err, "Failed checking whether the privacy page is published");
            false
        }
    };
    ctx.insert("has_privacy_page", &has_privacy_page);
    ctx
}

fn render_template(
    state: &AppState,
    template: &str,
    ctx: &Context,
    status: StatusCode,
) -> Response {
    match state.tera.render(template, ctx) {
        Ok(html) => (status, Html(html)).into_response(),
        Err(err) => {
            tracing::error!(template = %template, error = %err, "Failed rendering template");
            render_error_page(state, StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

pub fn render_error_page(state: &AppState, status: StatusCode) -> Response {
    let mut ctx = base_context(state, "");
    ctx.insert("page_title", &state.profile.page_title("Error"));
    ctx.insert("meta_description", "An unexpected error occurred.");
    ctx.insert("canonical_url", &state.config.site_url);
    ctx.insert("robots", "noindex, nofollow");

    match state.tera.render("error.html", &ctx) {
        Ok(html) => (status, Html(html)).into_response(),
        Err(_) => (
            status,
            Html(
                "<!doctype html><html lang=\"en\"><head><title>Error</title></head>\
                 <body><main id=\"content\"><h1>This page didn’t load</h1>\
                 <p><a href=\"/\">Return home</a></p></main></body></html>",
            ),
        )
            .into_response(),
    }
}

pub async fn not_found_handler(State(state): State<Arc<AppState>>) -> Response {
    render_not_found(&state)
}

pub fn render_not_found(state: &AppState) -> Response {
    let mut ctx = base_context(state, "");
    ctx.insert("page_title", "404");
    ctx.insert("meta_description", "Page not found.");
    ctx.insert("canonical_url", &state.config.site_url);
    ctx.insert("robots", "noindex, follow");
    render_template(state, "404.html", &ctx, StatusCode::NOT_FOUND)
}

pub async fn home_handler(State(state): State<Arc<AppState>>) -> Response {
    let now = reference_now_utc();
    let posts = match list_published_post_summaries(&state.pool, Some(3)).await {
        Ok(rows) => rows
            .iter()
            .map(|r| to_post_card(r, now))
            .collect::<Vec<_>>(),
        Err(err) => {
            tracing::error!(error = %err, "Failed loading latest posts for Home");
            return render_error_page(&state, StatusCode::INTERNAL_SERVER_ERROR);
        }
    };

    let json_ld = serialize_json_ld(&json!([
        {
            "@context": "https://schema.org",
            "@type": "WebSite",
            "name": state.profile.site_name,
            "url": state.config.site_url,
        },
        {
            "@context": "https://schema.org",
            "@type": "Person",
            "name": state.profile.site_name,
            "url": state.config.site_url,
            "jobTitle": state.profile.job_title,
        }
    ]));

    let mut ctx = public_context(&state, "/").await;
    ctx.insert("page_title", &state.profile.home_title);
    ctx.insert("meta_description", &state.profile.home_description);
    ctx.insert("canonical_url", &state.config.absolute_url("/"));
    ctx.insert("json_ld", &json_ld);
    ctx.insert("posts", &posts);

    render_template(&state, "home.html", &ctx, StatusCode::OK)
}

pub async fn about_handler(State(state): State<Arc<AppState>>) -> Response {
    let about_title = state.profile.page_title("About");
    let json_ld = serialize_json_ld(&json!({
        "@context": "https://schema.org",
        "@type": "ProfilePage",
        "name": about_title,
        "url": state.config.absolute_url("/about"),
        "mainEntity": {
            "@type": "Person",
            "name": state.profile.site_name,
            "url": state.config.site_url,
        }
    }));

    let mut ctx = public_context(&state, "/about").await;
    ctx.insert("page_title", &about_title);
    ctx.insert("meta_description", &state.profile.about_description);
    ctx.insert("canonical_url", &state.config.absolute_url("/about"));
    ctx.insert("json_ld", &json_ld);
    ctx.insert("experience", &state.experience.experience);
    ctx.insert("likes", &state.interests.like);
    ctx.insert("dislikes", &state.interests.dislike);

    render_template(&state, "about.html", &ctx, StatusCode::OK)
}

pub async fn blog_index_handler(State(state): State<Arc<AppState>>) -> Response {
    let now = reference_now_utc();
    let posts = match list_published_post_summaries(&state.pool, None).await {
        Ok(rows) => rows
            .iter()
            .map(|r| to_post_card(r, now))
            .collect::<Vec<_>>(),
        Err(err) => {
            tracing::error!(error = %err, "Failed loading blog index");
            return render_error_page(&state, StatusCode::INTERNAL_SERVER_ERROR);
        }
    };

    let mut ctx = public_context(&state, "/blog").await;
    ctx.insert("page_title", &state.profile.page_title("Blog"));
    ctx.insert(
        "meta_description",
        "Helpful tools, thoughtful articles and other findings from the web.",
    );
    ctx.insert("canonical_url", &state.config.absolute_url("/blog"));
    ctx.insert("posts", &posts);

    render_template(&state, "blog_index.html", &ctx, StatusCode::OK)
}

pub async fn blog_post_handler(
    State(state): State<Arc<AppState>>,
    Path(slug): Path<String>,
) -> Response {
    let post = match get_published_post_by_slug(&state.pool, &slug).await {
        Ok(Some(row)) => row,
        Ok(None) => return render_not_found(&state),
        Err(err) => {
            tracing::error!(slug = %slug, error = %err, "Failed loading blog post");
            return render_error_page(&state, StatusCode::INTERNAL_SERVER_ERROR);
        }
    };

    render_blog_post_response(&state, &post, false).await
}

pub async fn render_blog_post_response(
    state: &AppState,
    post: &ContentRow,
    is_preview: bool,
) -> Response {
    let canonical = state.config.absolute_url(&format!("/blog/{}", post.slug));
    let description = post
        .description
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            serde_json::from_str::<Vec<ContentBlock>>(&post.body_blocks_json)
                .ok()
                .and_then(|blocks| extract_fallback_description(&blocks))
        })
        .unwrap_or_else(|| format!("{} – a post on {}", post.title, state.profile.site_name));
    let og_image = match &post.social_media_sha256 {
        Some(sha) => state.config.absolute_url(&format!("/media/{sha}")),
        None => state
            .config
            .absolute_url(&format!("/og/blog/{}", post.slug)),
    };

    let json_ld = serialize_json_ld(&json!([
        {
            "@context": "https://schema.org",
            "@type": "BlogPosting",
            "headline": post.title,
            "description": description,
            "datePublished": post.published_at,
            "dateModified": post.modified_at.as_deref().or(post.published_at.as_deref()),
            "url": canonical,
            "image": og_image,
            "author": {
                "@type": "Person",
                "name": state.profile.site_name,
                "url": state.config.absolute_url("/about"),
            }
        },
        {
            "@context": "https://schema.org",
            "@type": "BreadcrumbList",
            "itemListElement": [
                { "@type": "ListItem", "position": 1, "name": "Home", "item": state.config.absolute_url("/") },
                { "@type": "ListItem", "position": 2, "name": "Blog", "item": state.config.absolute_url("/blog") },
                { "@type": "ListItem", "position": 3, "name": post.title, "item": canonical }
            ]
        }
    ]));

    let cover_video_embed = post
        .cover_video_url
        .as_deref()
        .and_then(extract_youtube_id)
        .map(|id| format!("https://www.youtube-nocookie.com/embed/{id}"));

    let mut ctx = public_context(state, "/blog").await;
    ctx.insert("page_title", &state.profile.page_title(&post.title));
    ctx.insert("meta_description", &description);
    ctx.insert("canonical_url", &canonical);
    ctx.insert("og_type", "article");
    ctx.insert("og_image", &og_image);
    ctx.insert("json_ld", &json_ld);
    ctx.insert("post", post);
    ctx.insert("is_preview", &is_preview);
    if is_preview {
        ctx.insert("robots", "noindex, nofollow");
    }
    ctx.insert(
        "published_display",
        &format_timeago(post.published_at.as_deref(), reference_now_utc()),
    );
    ctx.insert("cover_video_embed", &cover_video_embed);
    ctx.insert("share_url", &canonical);

    render_template(state, "blog_post.html", &ctx, StatusCode::OK)
}

pub async fn standalone_page_handler(
    State(state): State<Arc<AppState>>,
    Path(slug): Path<String>,
) -> Response {
    let page = match get_published_page_by_slug(&state.pool, &slug).await {
        Ok(Some(row)) => row,
        Ok(None) => return render_not_found(&state),
        Err(err) => {
            tracing::error!(slug = %slug, error = %err, "Failed loading standalone page");
            return render_error_page(&state, StatusCode::INTERNAL_SERVER_ERROR);
        }
    };

    let canonical = state.config.absolute_url(&format!("/{}", page.slug));
    let description = page
        .description
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            serde_json::from_str::<Vec<ContentBlock>>(&page.body_blocks_json)
                .ok()
                .and_then(|blocks| extract_fallback_description(&blocks))
        })
        .unwrap_or_else(|| {
            format!(
                "{} – a page on {}, the personal website of {}.",
                page.title, state.config.site_url, state.profile.site_name
            )
        });

    let mut ctx = public_context(&state, &format!("/{}", page.slug)).await;
    ctx.insert("page_title", &state.profile.page_title(&page.title));
    ctx.insert("meta_description", &description);
    ctx.insert("canonical_url", &canonical);
    ctx.insert("page", &page);

    render_template(&state, "standalone_page.html", &ctx, StatusCode::OK)
}

fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub async fn media_handler(
    State(state): State<Arc<AppState>>,
    Path(sha256): Path<String>,
) -> Response {
    if !is_valid_sha256_hex(&sha256) {
        return StatusCode::BAD_REQUEST.into_response();
    }

    let asset = match get_media_by_sha256(&state.pool, &sha256).await {
        Ok(Some(row)) => row,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(err) => {
            tracing::error!(sha256 = %sha256, error = %err, "DB error looking up media asset");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    // Guard against any path traversal in storage_path
    if asset.storage_path.contains("..")
        || asset.storage_path.contains('/')
        || asset.storage_path.contains('\\')
    {
        return StatusCode::BAD_REQUEST.into_response();
    }

    let full_path = state.config.media_dir.join(&asset.storage_path);
    let bytes = match fs::read(&full_path).await {
        Ok(b) => b,
        Err(_) => return StatusCode::NOT_FOUND.into_response(),
    };

    let mut res = Response::new(Body::from(bytes));
    let headers = res.headers_mut();
    if let Ok(ct) = HeaderValue::from_str(&asset.mime_type) {
        headers.insert(header::CONTENT_TYPE, ct);
    }
    res.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=31536000, immutable"),
    );
    res
}

#[derive(Debug, Deserialize)]
pub struct BooksQuery {
    pub filter: Option<String>,
}

pub async fn books_handler(
    State(state): State<Arc<AppState>>,
    Query(query): Query<BooksQuery>,
) -> Response {
    if !state.profile.features.books {
        return render_not_found(&state);
    }
    let rows = match list_books(&state.pool).await {
        Ok(r) => r,
        Err(err) => {
            tracing::error!(error = %err, "Failed loading /books");
            return render_error_page(&state, StatusCode::INTERNAL_SERVER_ERROR);
        }
    };

    let now = reference_now_utc();
    let (all_books, favorite_books) = partition_books(&rows, |d| format_timeago(d, now));
    let active_filter = if query.filter.as_deref() == Some("favorites") {
        "favorites"
    } else {
        "all"
    };

    let mut ctx = public_context(&state, "/books").await;
    ctx.insert("page_title", &state.profile.page_title("Books"));
    ctx.insert("meta_description", "Take a stroll through my bookshelf.");
    ctx.insert("canonical_url", &state.config.absolute_url("/books"));
    ctx.insert("active_filter", active_filter);
    ctx.insert("all_books", &all_books);
    ctx.insert("favorite_books", &favorite_books);

    render_template(&state, "books.html", &ctx, StatusCode::OK)
}

#[derive(Debug, Deserialize)]
pub struct ToolsQuery {
    pub tab: Option<String>,
}

pub async fn tools_handler(
    State(state): State<Arc<AppState>>,
    Query(query): Query<ToolsQuery>,
) -> Response {
    if !state.profile.features.tools {
        return render_not_found(&state);
    }
    let rows = match list_tools(&state.pool).await {
        Ok(r) => r,
        Err(err) => {
            tracing::error!(error = %err, "Failed loading /tools");
            return render_error_page(&state, StatusCode::INTERNAL_SERVER_ERROR);
        }
    };

    let tabs = group_tools_by_tabs(&rows);
    let default_tab = tabs
        .iter()
        .find(|t| !t.tools.is_empty())
        .map(|t| t.id.as_str())
        .unwrap_or(TOOL_PLATFORM_TABS[0].0);
    let active_tab = query
        .tab
        .as_deref()
        .and_then(|req| {
            TOOL_PLATFORM_TABS
                .iter()
                .find(|(id, _, platforms, _)| {
                    id.eq_ignore_ascii_case(req)
                        || platforms.iter().any(|p| p.eq_ignore_ascii_case(req))
                })
                .map(|(id, _, _, _)| *id)
        })
        .unwrap_or(default_tab);

    let mut ctx = public_context(&state, "/tools").await;
    ctx.insert("page_title", &state.profile.page_title("Tools"));
    ctx.insert(
        "meta_description",
        "All the great apps and tools that make my life easier and more fun.",
    );
    ctx.insert("canonical_url", &state.config.absolute_url("/tools"));
    ctx.insert("active_tab", active_tab);
    ctx.insert("tabs", &tabs);

    render_template(&state, "tools.html", &ctx, StatusCode::OK)
}

pub async fn bookmarks_handler(State(state): State<Arc<AppState>>) -> Response {
    if !state.profile.features.bookmarks {
        return render_not_found(&state);
    }
    let rows = match list_important_bookmarks(&state.pool, 30).await {
        Ok(r) => r,
        Err(err) => {
            tracing::error!(error = %err, "Failed loading /bookmarks");
            return render_error_page(&state, StatusCode::INTERNAL_SERVER_ERROR);
        }
    };

    let now = reference_now_utc();
    let bookmarks = map_bookmarks(&rows, |d| format_timeago(d, now));

    let mut ctx = public_context(&state, "/bookmarks").await;
    ctx.insert("page_title", &state.profile.page_title("Bookmarks"));
    ctx.insert("meta_description", "Discoveries from the World Wide Web.");
    ctx.insert("canonical_url", &state.config.absolute_url("/bookmarks"));
    ctx.insert("bookmarks", &bookmarks);

    render_template(&state, "bookmarks.html", &ctx, StatusCode::OK)
}

pub async fn photos_handler(State(state): State<Arc<AppState>>) -> Response {
    if !state.profile.features.photos {
        return render_not_found(&state);
    }
    let rows = match list_photos(&state.pool).await {
        Ok(r) => r,
        Err(err) => {
            tracing::error!(error = %err, "Failed loading /photos");
            return render_error_page(&state, StatusCode::INTERNAL_SERVER_ERROR);
        }
    };

    let trips = group_photos_by_trip(&rows);

    let mut ctx = public_context(&state, "/photos").await;
    ctx.insert("page_title", &state.profile.page_title("Photos"));
    ctx.insert("meta_description", "Photographs from trips.");
    ctx.insert("canonical_url", &state.config.absolute_url("/photos"));
    ctx.insert("trips", &trips);

    render_template(&state, "photos.html", &ctx, StatusCode::OK)
}

pub async fn newsletter_handler(State(state): State<Arc<AppState>>) -> Response {
    if !state.profile.features.newsletter {
        return render_not_found(&state);
    }
    let preview_url = env::var("NEWSLETTER_PREVIEW_URL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| state.profile.newsletter_preview_url.clone());

    let mut ctx = public_context(&state, "/newsletter").await;
    ctx.insert("page_title", &state.profile.page_title("Newsletter"));
    ctx.insert(
        "meta_description",
        "Helpful tools, thoughtful articles and other findings from the web. From my desk to yours.",
    );
    ctx.insert("canonical_url", &state.config.absolute_url("/newsletter"));
    ctx.insert("preview_embed_url", &preview_url);

    render_template(&state, "newsletter.html", &ctx, StatusCode::OK)
}

pub async fn webmanifest_handler(State(state): State<Arc<AppState>>) -> Response {
    let body = serde_json::to_string_pretty(&json!({
        "name": state.profile.site_name,
        "short_name": state.profile.short_name,
        "icons": [
            {
                "src": "/static/favicons/android-chrome-192x192.png",
                "sizes": "192x192",
                "type": "image/png"
            },
            {
                "src": "/static/favicons/android-chrome-512x512.png",
                "sizes": "512x512",
                "type": "image/png"
            }
        ],
        "theme_color": state.profile.theme_color,
        "background_color": "#ffffff",
        "display": "standalone"
    }))
    .unwrap_or_else(|_| "{}".to_string());

    let mut res = Response::new(Body::from(body));
    res.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/manifest+json; charset=utf-8"),
    );
    res.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=3600"),
    );
    res
}
