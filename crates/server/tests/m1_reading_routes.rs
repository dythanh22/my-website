use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use std::path::PathBuf;
use std::sync::Arc;
use tempfile::TempDir;
use tower::ServiceExt;

use site_server::config::AppConfig;
use site_server::db::connect_and_migrate;
use site_server::importer::import_fixtures;
use site_server::{AppState, build_router};

fn repo_root() -> PathBuf {
    // CARGO_MANIFEST_DIR = <repo>/crates/server
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

async fn setup_app() -> (TempDir, axum::Router, sqlx::SqlitePool, PathBuf) {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("test.db");
    let media_dir = tmp.path().join("media");
    let db_url = format!("sqlite://{}?mode=rwc", db_path.display());

    let pool = connect_and_migrate(&db_url).await.unwrap();

    let fixtures_path = repo_root().join("baseline/fixtures/fixtures.json");
    let src_media = repo_root().join("baseline/fixtures/media");
    import_fixtures(&pool, &fixtures_path, &src_media, &media_dir)
        .await
        .unwrap();

    let config = AppConfig {
        host: "127.0.0.1".into(),
        port: 3100,
        database_url: db_url,
        media_dir: media_dir.clone(),
        og_cache_dir: tmp.path().join("og-cache"),
        static_dir: repo_root().join("static"),
        static_override_dir: None,
        templates_dir: repo_root().join("templates"),
        data_dir: repo_root().join("data"),
        assets_dir: repo_root().join("assets"),
        site_url: "https://danielwirtz.com".into(),
        revalidate_secret: Some("test-secret".into()),
        openlibrary_base_url: None,
        allow_loopback_upstream: false,
        trusted_proxy_cidrs: vec![],
        buttondown_api_key: None,
        buttondown_api_url: "https://api.buttondown.email/v1/subscribers".into(),
        admin_totp_key: None,
        media_max_concurrent: 2,
    };

    let state = Arc::new(AppState::new(config, pool.clone()).unwrap());
    let router = build_router(state);
    (tmp, router, pool, media_dir)
}

async fn get_text(app: &axum::Router, uri: &str) -> (StatusCode, axum::http::HeaderMap, String) {
    let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let body = res.into_body().collect().await.unwrap().to_bytes();
    (status, headers, String::from_utf8_lossy(&body).to_string())
}

#[tokio::test]
async fn importer_is_idempotent_and_updates_existing_content() {
    let (_tmp, _app, pool, media_dir) = setup_app().await;
    let fixtures_path = repo_root().join("baseline/fixtures/fixtures.json");
    let src_media = repo_root().join("baseline/fixtures/media");

    let (count_before,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM contents")
        .fetch_one(&pool)
        .await
        .unwrap();
    let (media_before,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM media_assets")
        .fetch_one(&pool)
        .await
        .unwrap();

    // Run import a second time
    import_fixtures(&pool, &fixtures_path, &src_media, &media_dir)
        .await
        .unwrap();

    let (count_after,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM contents")
        .fetch_one(&pool)
        .await
        .unwrap();
    let (media_after,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM media_assets")
        .fetch_one(&pool)
        .await
        .unwrap();

    assert_eq!(count_before, count_after);
    assert_eq!(media_before, media_after);
    assert_eq!(count_after, 8); // 5 posts + 3 pages

    // Modify title for same source_id and re-import to confirm in-place update
    let mut json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&fixtures_path).unwrap()).unwrap();
    json["posts"][0]["title"] =
        serde_json::Value::String("Designing Calm Systems (Updated)".into());
    let modified_path = _tmp.path().join("fixtures-updated.json");
    std::fs::write(&modified_path, serde_json::to_string(&json).unwrap()).unwrap();

    let skipped = site_server::importer::import_with_overwrite(
        &pool,
        &modified_path,
        &src_media,
        &media_dir,
        false,
    )
    .await
    .unwrap();
    assert_eq!(
        skipped.posts_upserted
            + skipped.pages_upserted
            + skipped.photos_upserted
            + skipped.tools_upserted
            + skipped.books_upserted
            + skipped.bookmarks_upserted,
        0
    );
    let unchanged: String =
        sqlx::query_scalar("SELECT title FROM contents WHERE slug = 'designing-calm-systems'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_ne!(unchanged, "Designing Calm Systems (Updated)");

    import_fixtures(&pool, &modified_path, &src_media, &media_dir)
        .await
        .unwrap();

    let (updated_title,): (String,) =
        sqlx::query_as("SELECT title FROM contents WHERE slug = 'designing-calm-systems'")
            .fetch_one(&pool)
            .await
            .unwrap();
    let (count_updated,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM contents")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(updated_title, "Designing Calm Systems (Updated)");
    assert_eq!(count_updated, count_before);
}

#[tokio::test]
async fn home_caps_at_three_published_posts_and_hides_drafts() {
    let (_tmp, app, _pool, _media) = setup_app().await;
    let (status, headers, html) = get_text(&app, "/").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers.get("x-frame-options").unwrap(), "DENY");
    assert!(headers.contains_key("content-security-policy-report-only"));
    assert_eq!(html.matches("<main").count(), 1);
    assert!(html.contains("Daniel Wirtz – Senior Design Engineer"));
    assert!(html.contains("\"@type\":\"WebSite\""));
    assert!(html.contains("\"@type\":\"Person\""));
    assert_eq!(html.matches("class=\"post-card\"").count(), 3);
    assert!(html.contains("Posted "));
    assert!(!html.contains("unpublished-draft-notes"));
}

#[tokio::test]
async fn blog_index_lists_all_four_published_posts_without_drafts() {
    let (_tmp, app, _pool, _media) = setup_app().await;
    let (status, _headers, html) = get_text(&app, "/blog").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(html.matches("class=\"post-card\"").count(), 4);
    assert!(!html.contains("unpublished-draft-notes"));
    // Deterministic ordering: alpha before beta for same publishDate
    let pos_alpha = html.find("notes-on-typography-alpha").unwrap();
    let pos_beta = html.find("notes-on-typography-beta").unwrap();
    assert!(pos_alpha < pos_beta);
}

#[tokio::test]
async fn rich_blog_post_renders_all_blocks_and_metadata() {
    let (_tmp, app, _pool, _media) = setup_app().await;
    let (status, _headers, html) = get_text(&app, "/blog/designing-calm-systems").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(html.matches("<main").count(), 1);
    assert!(html.contains("Designing Calm Systems – Daniel Wirtz"));
    assert!(html.contains("class=\"notion-content\""));
    assert!(html.contains("id=\"10000000000040008000000000000102\""));
    assert!(html.contains("class=\"notion-simple-table\""));
    assert!(html.contains("class=\"notion-callout\""));
    assert!(html.contains("rate-limit.ts"));
    let decoded = html.replace("&#x2F;", "/");
    assert!(decoded.contains("youtube-nocookie.com/embed/dQw4w9WgXcQ"));
    assert!(html.contains("\"@type\":\"BlogPosting\""));
    assert!(html.contains("\"@type\":\"BreadcrumbList\""));
    assert!(html.contains("/media/"));
}

#[tokio::test]
async fn video_cover_post_trims_fallback_description_under_160_chars() {
    let (_tmp, app, _pool, _media) = setup_app().await;
    let (status, _headers, html) = get_text(&app, "/blog/building-with-video-covers").await;

    assert_eq!(status, StatusCode::OK);
    let decoded = html.replace("&#x2F;", "/");
    assert!(decoded.contains("youtube-nocookie.com/embed/dQw4w9WgXcQ"));
    assert!(html.contains("under one…"));
}

#[tokio::test]
async fn draft_post_and_draft_page_return_404_with_noindex() {
    let (_tmp, app, _pool, _media) = setup_app().await;

    for path in [
        "/blog/unpublished-draft-notes",
        "/blog/does-not-exist",
        "/draft-secret-page",
        "/missing-standalone-slug",
    ] {
        let (status, _headers, html) = get_text(&app, path).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "path={path}");
        assert!(html.contains("<title>404</title>"), "path={path}");
        assert!(html.contains("noindex, follow"), "path={path}");
        assert!(html.contains("Return home"), "path={path}");
    }
}

#[tokio::test]
async fn static_about_takes_precedence_and_privacy_renders() {
    let (_tmp, app, _pool, _media) = setup_app().await;

    let (about_status, _h, about_html) = get_text(&app, "/about").await;
    assert_eq!(about_status, StatusCode::OK);
    assert!(about_html.contains("Facilitator School"));
    assert!(about_html.contains("/static/images/companies/facilitator-school.jpg"));
    assert!(about_html.contains(" :: "));
    assert!(about_html.contains("About this page"));
    assert_eq!(about_html.matches("href=\"/privacy\"").count(), 2);
    assert!(!about_html.contains("COLLISION_MARKER_SHOULD_NOT_RENDER_ON_ABOUT"));

    let (priv_status, _h, priv_html) = get_text(&app, "/privacy").await;
    assert_eq!(priv_status, StatusCode::OK);
    assert!(priv_html.contains("Privacy – Daniel Wirtz"));
    assert!(priv_html.contains("standalone /{slug}"));
}

#[tokio::test]
async fn media_route_serves_immutable_png_and_rejects_traversal() {
    let (_tmp, app, pool, _media) = setup_app().await;

    let (sha,): (String,) = sqlx::query_as("SELECT sha256 FROM media_assets LIMIT 1")
        .fetch_one(&pool)
        .await
        .unwrap();

    let req = Request::builder()
        .uri(format!("/media/{sha}"))
        .body(Body::empty())
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        res.headers().get(header::CONTENT_TYPE).unwrap(),
        "image/png"
    );
    assert_eq!(
        res.headers().get(header::CACHE_CONTROL).unwrap(),
        "public, max-age=31536000, immutable"
    );

    // Path traversal / invalid sha256 rejected with 400
    let (bad_status, _, _) = get_text(&app, "/media/..%2Fetc%2Fpasswd").await;
    assert_eq!(bad_status, StatusCode::BAD_REQUEST);

    // Unknown valid-length hex returns 404
    let (missing_status, _, _) = get_text(&app, &format!("/media/{}", "0".repeat(64))).await;
    assert_eq!(missing_status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn default_og_image_from_home_and_about_returns_200_image() {
    let (_tmp, app, _pool, _media) = setup_app().await;

    for page_path in ["/", "/about"] {
        let (status, _h, html) = get_text(&app, page_path).await;
        assert_eq!(status, StatusCode::OK);
        let marker = "property=\"og:image\" content=\"";
        let start = html.find(marker).expect("og:image meta present") + marker.len();
        let end = html[start..].find('"').unwrap() + start;
        let og_url = html[start..end].replace("&#x2F;", "/");
        let asset_path = og_url
            .strip_prefix("https://danielwirtz.com")
            .expect("og:image uses site_url");

        let req = Request::builder()
            .uri(asset_path)
            .body(Body::empty())
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK, "og_url={og_url}");
        let ct = res
            .headers()
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(ct.starts_with("image/"), "unexpected content-type: {ct}");
    }
}

#[tokio::test]
async fn db_read_failure_returns_500_error_page_not_404() {
    let (_tmp, app, pool, _media) = setup_app().await;
    pool.close().await;

    for path in ["/", "/blog", "/blog/designing-calm-systems", "/privacy"] {
        let (status, _h, html) = get_text(&app, path).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "path={path}");
        assert!(html.contains("This page didn’t load"), "path={path}");
    }
}
