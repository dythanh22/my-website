use axum::extract::State;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use std::collections::HashSet;
use std::sync::Arc;

use crate::AppState;
use crate::db::{
    PostSummaryRow, SitemapEntry, list_published_page_sitemap_entries,
    list_published_post_sitemap_entries, list_published_post_summaries,
};

const FEED_TITLE: &str = "Blog – Daniel Wirtz";
const FEED_DESCRIPTION: &str =
    "Helpful tools, thoughtful articles and other findings from the web.";

pub const STATIC_SITEMAP_ROUTES: &[&str] = &[
    "",
    "/about",
    "/blog",
    "/books",
    "/bookmarks",
    "/newsletter",
    "/photos",
    "/tools",
];

/// Drops characters disallowed by XML 1.0 and escapes XML entities (`&`, `<`, `>`, `"`, `'`).
pub fn escape_xml(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        let code = ch as u32;
        let allowed = matches!(code, 0x09 | 0x0A | 0x0D | 0x20..=0xD7FF | 0xE000..=0xFFFD | 0x10000..=0x10FFFF);
        if !allowed {
            continue;
        }
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

fn format_rfc822(raw: &str) -> Option<String> {
    let dt = DateTime::parse_from_rfc3339(raw).ok()?;
    Some(
        dt.with_timezone(&Utc)
            .format("%a, %d %b %Y %H:%M:%S GMT")
            .to_string(),
    )
}

pub fn build_rss_xml(
    posts: &[PostSummaryRow],
    site_url: &str,
    fallback_now: DateTime<Utc>,
) -> String {
    build_rss_xml_with_meta(posts, site_url, FEED_TITLE, FEED_DESCRIPTION, fallback_now)
}

pub fn build_rss_xml_with_meta(
    posts: &[PostSummaryRow],
    site_url: &str,
    feed_title: &str,
    feed_description: &str,
    fallback_now: DateTime<Utc>,
) -> String {
    let base = site_url.trim_end_matches('/');
    let abs = |p: &str| {
        if p.is_empty() || p == "/" {
            base.to_string()
        } else {
            format!("{base}{p}")
        }
    };

    let valid_posts: Vec<&PostSummaryRow> = posts
        .iter()
        .filter(|p| {
            p.status == "published" && !p.title.trim().is_empty() && !p.slug.trim().is_empty()
        })
        .collect();

    let latest_dt = valid_posts
        .iter()
        .filter_map(|p| {
            let candidate = p.modified_at.as_deref().or(p.published_at.as_deref())?;
            DateTime::parse_from_rfc3339(candidate)
                .ok()
                .map(|dt| dt.with_timezone(&Utc))
        })
        .max()
        .unwrap_or(fallback_now);

    let last_build = latest_dt.format("%a, %d %b %Y %H:%M:%S GMT").to_string();

    let mut xml = String::new();
    xml.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    xml.push_str("<rss version=\"2.0\" xmlns:atom=\"http://www.w3.org/2005/Atom\">\n");
    xml.push_str("  <channel>\n");
    xml.push_str(&format!("    <title>{}</title>\n", escape_xml(feed_title)));
    xml.push_str(&format!("    <link>{}</link>\n", escape_xml(&abs("/blog"))));
    xml.push_str(&format!(
        "    <description>{}</description>\n",
        escape_xml(feed_description)
    ));
    xml.push_str("    <language>en</language>\n");
    xml.push_str(&format!(
        "    <lastBuildDate>{last_build}</lastBuildDate>\n"
    ));
    xml.push_str(&format!(
        "    <atom:link href=\"{}\" rel=\"self\" type=\"application/rss+xml\"/>\n",
        escape_xml(&abs("/rss.xml"))
    ));

    for post in valid_posts {
        let url = escape_xml(&abs(&format!("/blog/{}", post.slug)));
        xml.push_str("    <item>\n");
        xml.push_str(&format!(
            "      <title>{}</title>\n",
            escape_xml(&post.title)
        ));
        xml.push_str(&format!("      <link>{url}</link>\n"));
        xml.push_str(&format!("      <guid isPermaLink=\"true\">{url}</guid>\n"));
        if let Some(pub_str) = post.published_at.as_deref().and_then(format_rfc822) {
            xml.push_str(&format!("      <pubDate>{pub_str}</pubDate>\n"));
        }
        if let Some(desc) = post.description.as_deref().filter(|d| !d.trim().is_empty()) {
            xml.push_str(&format!(
                "      <description>{}</description>\n",
                escape_xml(desc)
            ));
        }
        xml.push_str("    </item>\n");
    }

    xml.push_str("  </channel>\n");
    xml.push_str("</rss>\n");
    xml
}

fn rss_backup_path(state: &AppState) -> std::path::PathBuf {
    state.config.og_cache_dir.join("last-good-rss.xml")
}

fn persist_last_good_rss(state: &AppState, xml: &str) {
    if let Ok(mut guard) = state.last_good_rss.write() {
        *guard = Some(xml.to_string());
    }
    let path = rss_backup_path(state);
    if let Some(parent) = path.parent()
        && std::fs::create_dir_all(parent).is_ok()
    {
        let tmp = parent.join(format!(".last-good-rss.{}.tmp", uuid::Uuid::new_v4()));
        if std::fs::write(&tmp, xml).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }
}

fn load_last_good_rss(state: &AppState) -> Option<String> {
    if let Ok(guard) = state.last_good_rss.read()
        && let Some(cached) = guard.as_ref()
    {
        return Some(cached.clone());
    }
    std::fs::read_to_string(rss_backup_path(state)).ok()
}

/// Attempts to rebuild RSS from SQLite and atomically replaces the last-good feed ONLY on success.
/// Never discards a previously valid feed if SQLite read fails.
pub async fn refresh_rss_cache(state: &AppState) -> anyhow::Result<String> {
    let posts = list_published_post_summaries(&state.pool, None).await?;
    let rendered = build_rss_xml_with_meta(
        &posts,
        &state.config.site_url,
        &state.profile.feed_title(),
        &state.profile.feed_description,
        Utc::now(),
    );
    persist_last_good_rss(state, &rendered);
    Ok(rendered)
}

pub async fn rss_handler(State(state): State<Arc<AppState>>) -> Response {
    let xml = match refresh_rss_cache(&state).await {
        Ok(rendered) => rendered,
        Err(err) => {
            tracing::error!(error = %err, "Failed loading posts for /rss.xml");
            if let Some(cached) = load_last_good_rss(&state) {
                cached
            } else {
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
        }
    };

    let mut res = (StatusCode::OK, xml).into_response();
    res.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/xml; charset=utf-8"),
    );
    res.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=3600, s-maxage=3600"),
    );
    res
}

pub fn build_sitemap_xml(posts: &[SitemapEntry], pages: &[SitemapEntry], site_url: &str) -> String {
    build_sitemap_xml_with_routes(posts, pages, site_url, STATIC_SITEMAP_ROUTES)
}

pub fn build_sitemap_xml_with_routes(
    posts: &[SitemapEntry],
    pages: &[SitemapEntry],
    site_url: &str,
    static_routes: &[&str],
) -> String {
    let base = site_url.trim_end_matches('/');
    let abs = |p: &str| {
        if p.is_empty() || p == "/" {
            base.to_string()
        } else {
            format!("{base}{p}")
        }
    };
    let static_set: HashSet<&str> = static_routes.iter().copied().collect();

    let mut xml = String::new();
    xml.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    xml.push_str("<urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\n");

    for path in static_routes {
        xml.push_str("<url>\n");
        xml.push_str(&format!("<loc>{}</loc>\n", escape_xml(&abs(path))));
        xml.push_str("</url>\n");
    }

    for post in posts.iter().filter(|p| p.status == "published") {
        xml.push_str("<url>\n");
        xml.push_str(&format!(
            "<loc>{}</loc>\n",
            escape_xml(&abs(&format!("/blog/{}", post.slug)))
        ));
        if let Some(lastmod) = post.modified_at.as_deref().or(post.published_at.as_deref()) {
            xml.push_str(&format!("<lastmod>{}</lastmod>\n", escape_xml(lastmod)));
        }
        xml.push_str("</url>\n");
    }

    for page in pages.iter().filter(|p| p.status == "published") {
        let route = format!("/{}", page.slug);
        if static_set.contains(route.as_str()) {
            continue;
        }
        xml.push_str("<url>\n");
        xml.push_str(&format!("<loc>{}</loc>\n", escape_xml(&abs(&route))));
        xml.push_str("</url>\n");
    }

    xml.push_str("</urlset>\n");
    xml
}

pub async fn sitemap_handler(State(state): State<Arc<AppState>>) -> Response {
    // Graceful partial failure: a failing branch yields empty entries instead of failing sitemap.
    let posts = match list_published_post_sitemap_entries(&state.pool).await {
        Ok(rows) => rows,
        Err(err) => {
            tracing::error!(error = %err, "Sitemap: failed loading blog posts");
            Vec::new()
        }
    };
    let pages = match list_published_page_sitemap_entries(&state.pool).await {
        Ok(rows) => rows,
        Err(err) => {
            tracing::error!(error = %err, "Sitemap: failed loading standalone pages");
            Vec::new()
        }
    };

    let static_routes = state.profile.enabled_static_sitemap_routes();
    let xml = build_sitemap_xml_with_routes(&posts, &pages, &state.config.site_url, &static_routes);
    let mut res = (StatusCode::OK, xml).into_response();
    res.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/xml; charset=utf-8"),
    );
    res.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=3600, s-maxage=3600"),
    );
    res
}

pub async fn robots_handler(State(state): State<Arc<AppState>>) -> Response {
    let body = format!(
        "User-Agent: *\nAllow: /\nAllow: /api/book-cover\nAllow: /api/tool-icon\nDisallow: /api/\n\nHost: {}\nSitemap: {}/sitemap.xml\n",
        state.config.site_url, state.config.site_url
    );
    let mut res = (StatusCode::OK, body).into_response();
    res.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_xml_strips_invalid_control_chars_and_escapes_entities() {
        let raw = "A & B <tag> \"q\" 's' \u{0000}\u{0008}\u{000B}\u{000C} ok";
        assert_eq!(
            escape_xml(raw),
            "A &amp; B &lt;tag&gt; &quot;q&quot; &apos;s&apos;  ok"
        );
    }
}
