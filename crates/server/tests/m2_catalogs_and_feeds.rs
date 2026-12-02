use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use axum::routing::get;
use http_body_util::BodyExt;
use sqlx::SqlitePool;
use sqlx::migrate::Migrator;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tower::ServiceExt;

use site_server::config::AppConfig;
use site_server::db::connect_and_migrate;
use site_server::importer::import_fixtures;
use site_server::{AppState, build_router};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

async fn setup_m2_app(
    revalidate_secret: Option<String>,
    openlibrary_base_url: Option<String>,
    allow_loopback_upstream: bool,
) -> (TempDir, Router, SqlitePool, Arc<AppState>) {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("m2.db");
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
        media_dir,
        og_cache_dir: tmp.path().join("og-cache"),
        static_dir: repo_root().join("static"),
        static_override_dir: None,
        templates_dir: repo_root().join("templates"),
        data_dir: repo_root().join("data"),
        assets_dir: repo_root().join("assets"),
        site_url: "https://danielwirtz.com".into(),
        revalidate_secret,
        openlibrary_base_url,
        allow_loopback_upstream,
        trusted_proxy_cidrs: vec![],
        buttondown_api_key: None,
        buttondown_api_url: "https://api.buttondown.email/v1/subscribers".into(),
        admin_totp_key: None,
        media_max_concurrent: 2,
    };

    let state = Arc::new(AppState::new(config, pool.clone()).unwrap());
    let router = build_router(state.clone());
    (tmp, router, pool, state)
}

async fn send_req(
    app: &Router,
    req: Request<Body>,
) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let bytes = res.into_body().collect().await.unwrap().to_bytes().to_vec();
    (status, headers, bytes)
}

async fn get_text(app: &Router, uri: &str) -> (StatusCode, axum::http::HeaderMap, String) {
    let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
    let (status, headers, bytes) = send_req(app, req).await;
    (status, headers, String::from_utf8_lossy(&bytes).to_string())
}

#[tokio::test]
async fn migration_upgrades_existing_m1_db_with_data_to_m2_without_loss() {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("m1-upgrade.db");
    let media_dir = tmp.path().join("media");
    std::fs::create_dir_all(&media_dir).unwrap();
    let db_url = format!("sqlite://{}?mode=rwc", db_path.display());

    // 1. Copy ONLY 0001_initial.sql into a temp migrations dir to simulate an existing M1 DB
    let m1_mig_dir = tmp.path().join("m1-migrations");
    std::fs::create_dir_all(&m1_mig_dir).unwrap();
    std::fs::copy(
        repo_root().join("migrations/0001_initial.sql"),
        m1_mig_dir.join("0001_initial.sql"),
    )
    .unwrap();

    let opts = SqliteConnectOptions::from_str(&db_url)
        .unwrap()
        .create_if_missing(true);
    let m1_pool = SqlitePoolOptions::new().connect_with(opts).await.unwrap();
    Migrator::new(m1_mig_dir)
        .await
        .unwrap()
        .run(&m1_pool)
        .await
        .unwrap();

    // 2. Seed real M1 media + published blog post on the M1-only schema
    let png_bytes =
        std::fs::read(repo_root().join("baseline/fixtures/media/cover-landscape.png")).unwrap();
    let sha = "a".repeat(64);
    std::fs::write(media_dir.join(format!("{sha}.png")), &png_bytes).unwrap();
    sqlx::query(
        "INSERT INTO media_assets (id, sha256, storage_path, mime_type, width, height, created_at) \
         VALUES ('m1-media', ?, ?, 'image/png', 1200, 675, '2026-10-01T00:00:00Z')",
    )
    .bind(&sha)
    .bind(format!("{sha}.png"))
    .execute(&m1_pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO contents (id, kind, slug, title, description, status, published_at, modified_at, cover_media_id, source_id, body_blocks_json, body_html) \
         VALUES ('m1-post', 'post', 'm1-existing-post', 'M1 Existing Post', 'Preserved across upgrade', 'published', '2026-10-01T00:00:00Z', '2026-10-01T00:00:00Z', 'm1-media', 'm1-post', '[]', '<div class=\"notion-content\"><p>M1 body</p></div>')",
    )
    .execute(&m1_pool)
    .await
    .unwrap();
    m1_pool.close().await;

    // 3. Upgrade the existing M1 DB using full migrations (applies 0002_catalogs.sql)
    let upgraded_pool = connect_and_migrate(&db_url).await.unwrap();
    let config = AppConfig {
        host: "127.0.0.1".into(),
        port: 3100,
        database_url: db_url,
        media_dir,
        og_cache_dir: tmp.path().join("og-cache"),
        static_dir: repo_root().join("static"),
        static_override_dir: None,
        templates_dir: repo_root().join("templates"),
        data_dir: repo_root().join("data"),
        assets_dir: repo_root().join("assets"),
        site_url: "https://danielwirtz.com".into(),
        revalidate_secret: None,
        openlibrary_base_url: None,
        allow_loopback_upstream: false,
        trusted_proxy_cidrs: vec![],
        buttondown_api_key: None,
        buttondown_api_url: "https://api.buttondown.email/v1/subscribers".into(),
        admin_totp_key: None,
        media_max_concurrent: 2,
    };
    let app = build_router(Arc::new(AppState::new(config, upgraded_pool).unwrap()));

    // 4. Verify pre-existing M1 post and media URL are intact, AND new M2 routes work
    let (post_st, _, post_html) = get_text(&app, "/blog/m1-existing-post").await;
    assert_eq!(post_st, StatusCode::OK);
    assert!(post_html.contains("M1 Existing Post"));
    assert!(post_html.contains(&format!("/media/{sha}")));

    let (media_st, _, media_bytes) = send_req(
        &app,
        Request::builder()
            .uri(format!("/media/{sha}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(media_st, StatusCode::OK);
    assert_eq!(media_bytes, png_bytes);

    let (books_st, _, _) = get_text(&app, "/books").await;
    assert_eq!(books_st, StatusCode::OK);
}

#[tokio::test]
async fn books_asymmetric_filters_and_local_cover_proxy_contracts() {
    let (_tmp, app, _pool, _state) = setup_m2_app(None, None, false).await;

    let (status, _, html_all) = get_text(&app, "/books").await;
    assert_eq!(status, StatusCode::OK);
    let all_section = html_all
        .split("id=\"books-panel-all\"")
        .nth(1)
        .unwrap()
        .split("id=\"books-panel-favorites\"")
        .next()
        .unwrap();
    assert!(all_section.contains("The Design of Everyday Things"));
    assert!(all_section.contains("Undated Reference Manual"));
    assert!(!all_section.contains("Favorite Unread Essay"));
    assert!(
        all_section.find("The Design of Everyday Things").unwrap()
            < all_section.find("Undated Reference Manual").unwrap()
    );

    let fav_section = html_all
        .split("id=\"books-panel-favorites\"")
        .nth(1)
        .unwrap();
    assert!(fav_section.contains("Favorite Unread Essay"));
    assert!(fav_section.contains("The Design of Everyday Things"));
    assert!(!fav_section.contains("Undated Reference Manual"));

    // Local cover proxy hit -> 200 image/png + long cache
    let (st, hdrs, bytes) = send_req(
        &app,
        Request::builder()
            .uri("/api/book-cover?title=The+Design+of+Everyday+Things&author=Don+Norman")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(hdrs.get(header::CONTENT_TYPE).unwrap(), "image/png");
    assert_eq!(
        hdrs.get(header::CACHE_CONTROL).unwrap(),
        "public, max-age=604800, s-maxage=2592000, stale-while-revalidate=31536000"
    );
    assert!(bytes.starts_with(b"\x89PNG"));

    let (bad_st, bad_hdrs, _) = get_text(&app, "/api/book-cover?title=").await;
    assert_eq!(bad_st, StatusCode::BAD_REQUEST);
    assert_eq!(bad_hdrs.get(header::CACHE_CONTROL).unwrap(), "no-store");

    let (miss_st, miss_hdrs, _) = get_text(&app, "/api/book-cover?title=Nonexistent+Book").await;
    assert_eq!(miss_st, StatusCode::NOT_FOUND);
    assert_eq!(
        miss_hdrs.get(header::CACHE_CONTROL).unwrap(),
        "public, max-age=3600, s-maxage=3600"
    );
}

#[tokio::test]
async fn proxy_enforces_allowlist_across_redirects_and_fallback_sources() {
    let valid_png =
        std::fs::read(repo_root().join("baseline/fixtures/media/book-cover.png")).unwrap();
    let png_for_final = valid_png.clone();
    let png_for_ol = valid_png.clone();

    let mock_router = Router::new()
        .route(
            "/broken-first",
            get(|| async {
                (
                    StatusCode::OK,
                    [(header::CONTENT_TYPE, "text/html")],
                    "not an image",
                )
            }),
        )
        .route(
            "/redirect-ok",
            get(|| async { (StatusCode::FOUND, [(header::LOCATION, "/final-png")]) }),
        )
        .route(
            "/redirect-evil",
            get(|| async {
                (
                    StatusCode::FOUND,
                    [(header::LOCATION, "https://evil.example.com/steal.png")],
                )
            }),
        )
        .route(
            "/final-png",
            get(move || {
                let data = png_for_final.clone();
                async move { (StatusCode::OK, [(header::CONTENT_TYPE, "image/png")], data) }
            }),
        )
        .route(
            "/search.json",
            get(|| async { axum::Json(serde_json::json!({ "docs": [{ "cover_i": 4242 }] })) }),
        )
        .route(
            "/b/id/4242-L.jpg",
            get(move || {
                let data = png_for_ol.clone();
                async move { (StatusCode::OK, [(header::CONTENT_TYPE, "image/png")], data) }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, mock_router).await;
    });
    let mock_base = format!("http://{mock_addr}");

    // 1. Valid redirect to allowed host succeeds; disallowed redirect target is rejected (404)
    let (_tmp, app_no_ol, pool_no_ol, _) = setup_m2_app(None, None, true).await;
    sqlx::query(
        "INSERT INTO books (id, title, author, is_read, is_favorite, external_cover_url, source_id) VALUES \
         ('b-redir-ok', 'Allowed Redirect Book', 'Author', 1, 0, ?, 'b-redir-ok'), \
         ('b-redir-evil', 'Evil Redirect Book', 'Author', 1, 0, ?, 'b-redir-evil')",
    )
    .bind(format!("{mock_base}/redirect-ok"))
    .bind(format!("{mock_base}/redirect-evil"))
    .execute(&pool_no_ol)
    .await
    .unwrap();

    let (ok_st, _, ok_bytes) = send_req(
        &app_no_ol,
        Request::builder()
            .uri("/api/book-cover?title=Allowed+Redirect+Book&author=Author")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(ok_st, StatusCode::OK);
    assert_eq!(ok_bytes, valid_png);

    let (evil_st, _, _) = send_req(
        &app_no_ol,
        Request::builder()
            .uri("/api/book-cover?title=Evil+Redirect+Book&author=Author")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(evil_st, StatusCode::NOT_FOUND);

    // 2. First source returns text/html -> falls back cleanly to Open Library
    let (_tmp2, app_ol, pool_ol, _) = setup_m2_app(None, Some(mock_base.clone()), true).await;
    sqlx::query(
        "INSERT INTO books (id, title, author, is_read, is_favorite, external_cover_url, source_id) \
         VALUES ('b-fallback', 'Fallback Test Book', 'Test Author', 1, 0, ?, 'b-fallback')",
    )
    .bind(format!("{mock_base}/broken-first"))
    .execute(&pool_ol)
    .await
    .unwrap();

    let (fb_st, _, fb_bytes) = send_req(
        &app_ol,
        Request::builder()
            .uri("/api/book-cover?title=Fallback+Test+Book&author=Test+Author")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(fb_st, StatusCode::OK);
    assert_eq!(fb_bytes, valid_png);
}

#[tokio::test]
async fn tools_tabs_mapping_and_icon_proxy_unknown_vs_expired_refresh() {
    let valid_png =
        std::fs::read(repo_root().join("baseline/fixtures/media/tool-icon.png")).unwrap();
    let png_clone = valid_png.clone();

    let mock_router = Router::new()
        .route("/expired-icon", get(|| async { StatusCode::GONE }))
        .route(
            "/fresh-icon",
            get(move || {
                let data = png_clone.clone();
                async move { (StatusCode::OK, [(header::CONTENT_TYPE, "image/png")], data) }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, mock_router).await;
    });
    let mock_base = format!("http://{mock_addr}");

    let refresh_calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = refresh_calls.clone();
    let fresh_url = format!("{mock_base}/fresh-icon");

    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("tools.db");
    let media_dir = tmp.path().join("media");
    let db_url = format!("sqlite://{}?mode=rwc", db_path.display());
    let pool = connect_and_migrate(&db_url).await.unwrap();
    import_fixtures(
        &pool,
        &repo_root().join("baseline/fixtures/fixtures.json"),
        &repo_root().join("baseline/fixtures/media"),
        &media_dir,
    )
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO tools (id, public_record_id, public_file_id, name, description, platform, link, is_affiliate, sort_key, external_icon_url, source_id) \
         VALUES ('recExpired0000001', 'recExpired0000001', 'attExpired0000001', 'Expired Tool', 'Desc', 'Mac', 'https://example.com', 0, 1, ?, 'recExpired0000001')",
    )
    .bind(format!("{mock_base}/expired-icon"))
    .execute(&pool)
    .await
    .unwrap();

    let config = AppConfig {
        host: "127.0.0.1".into(),
        port: 3100,
        database_url: db_url,
        media_dir,
        og_cache_dir: tmp.path().join("og-cache"),
        static_dir: repo_root().join("static"),
        static_override_dir: None,
        templates_dir: repo_root().join("templates"),
        data_dir: repo_root().join("data"),
        assets_dir: repo_root().join("assets"),
        site_url: "https://danielwirtz.com".into(),
        revalidate_secret: None,
        openlibrary_base_url: None,
        allow_loopback_upstream: true,
        trusted_proxy_cidrs: vec![],
        buttondown_api_key: None,
        buttondown_api_url: "https://api.buttondown.email/v1/subscribers".into(),
        admin_totp_key: None,
        media_max_concurrent: 2,
    };
    let mut state_raw = AppState::new(config, pool).unwrap();
    state_raw.tool_icon_refresher = Some(Arc::new(move |_rec, _file| {
        let calls = calls_ref.clone();
        let u = fresh_url.clone();
        Box::pin(async move {
            calls.fetch_add(1, Ordering::SeqCst);
            Some(u)
        })
    }));
    let app = build_router(Arc::new(state_raw));

    let (st, _, html) = get_text(&app, "/tools").await;
    assert_eq!(st, StatusCode::OK);
    assert!(html.contains("Pocket Notes Android"));
    assert!(html.contains("Reader Extension Chrome"));

    let (bad_st, bad_hdrs, _) = get_text(&app, "/api/tool-icon?record=bad&file=bad").await;
    assert_eq!(bad_st, StatusCode::BAD_REQUEST);
    assert_eq!(bad_hdrs.get(header::CACHE_CONTROL).unwrap(), "no-store");

    let (unk_st, unk_hdrs, _) = get_text(
        &app,
        "/api/tool-icon?record=recUnknown0000001&file=attUnknown0000001",
    )
    .await;
    assert_eq!(unk_st, StatusCode::NOT_FOUND);
    assert_eq!(
        unk_hdrs.get(header::CACHE_CONTROL).unwrap(),
        "public, max-age=300, s-maxage=300"
    );
    assert_eq!(refresh_calls.load(Ordering::SeqCst), 0);

    let (ref_st, ref_hdrs, bytes) = send_req(
        &app,
        Request::builder()
            .uri("/api/tool-icon?record=recExpired0000001&file=attExpired0000001")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(ref_st, StatusCode::OK);
    assert_eq!(ref_hdrs.get(header::CONTENT_TYPE).unwrap(), "image/png");
    assert_eq!(bytes, valid_png);
    assert_eq!(refresh_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn external_image_urls_are_escaped_and_non_https_schemes_rejected() {
    let (_tmp, app, pool, _state) = setup_m2_app(None, None, false).await;

    sqlx::query(
        "INSERT INTO bookmarks (id, title, excerpt, link, bookmark_type, cover_url, created_at, is_important, source_id) VALUES \
         ('bm-amp', 'Amp URL Bookmark', '', 'https://example.com', 'article', 'https://example.com/img.png?a=1&b=2', '2026-10-20T00:00:00Z', 1, 'bm-amp'), \
         ('bm-xss', 'XSS URL Bookmark', '', 'javascript:alert(1)', 'article', 'javascript:alert(1)', '2026-10-19T00:00:00Z', 1, 'bm-xss')",
    )
    .execute(&pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO photos (id, trip_name, external_url, width, height, caption, taken_at, source_id) VALUES \
         ('ph-amp', 'Escaping Trip', 'https://example.com/photo.png?w=800&q=85', 800, 600, 'Amp Photo', '2026-10-20', 'ph-amp'), \
         ('ph-bad', 'Escaping Trip', 'javascript:alert(2)', 800, 600, 'Bad Photo', '2026-10-21', 'ph-bad')",
    )
    .execute(&pool)
    .await
    .unwrap();

    let (_, _, bm_html) = get_text(&app, "/bookmarks").await;
    // Query `&` MUST be HTML-escaped as `&amp;` inside src attribute, and `javascript:` rejected
    assert!(bm_html.contains("a=1&amp;b=2"));
    assert!(!bm_html.contains("javascript:alert"));

    let (_, _, ph_html) = get_text(&app, "/photos").await;
    assert!(ph_html.contains("w=800&amp;q=85"));
    assert!(!ph_html.contains("javascript:alert"));
    assert!(!ph_html.contains("Bad Photo"));
}

#[tokio::test]
async fn rss_and_sitemap_match_xml_contract_item_by_item_and_og_png_valid() {
    let (_tmp, app, _pool, _state) = setup_m2_app(None, None, false).await;

    // Parse /rss.xml with real XML parser (roxmltree)
    let (rss_st, rss_hdrs, rss_xml) = get_text(&app, "/rss.xml").await;
    assert_eq!(rss_st, StatusCode::OK);
    assert!(
        rss_hdrs
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .contains("application/xml")
    );
    let rss_doc = roxmltree::Document::parse(&rss_xml).expect("valid RSS XML");
    let items: Vec<_> = rss_doc
        .descendants()
        .filter(|n| n.has_tag_name("item"))
        .collect();
    assert_eq!(items.len(), 4, "RSS must include exactly 4 published posts");
    let titles: Vec<_> = items
        .iter()
        .map(|it| {
            it.children()
                .find(|c| c.has_tag_name("title"))
                .unwrap()
                .text()
                .unwrap()
        })
        .collect();
    assert_eq!(
        titles,
        vec![
            "Designing Calm Systems",
            "Building With Video Covers",
            "Notes on Typography & Hierarchy",
            "Notes on Spacing Tokens",
        ]
    );
    // Exact M0 parity: Building With Video Covers has NO explicit description -> omitted from RSS
    let video_item = items[1];
    assert!(
        video_item
            .children()
            .find(|c| c.has_tag_name("description"))
            .is_none(),
        "Post without explicit description must omit <description> in RSS"
    );

    // Parse /sitemap.xml with real XML parser
    let (sm_st, _, sm_xml) = get_text(&app, "/sitemap.xml").await;
    assert_eq!(sm_st, StatusCode::OK);
    let sm_doc = roxmltree::Document::parse(&sm_xml).expect("valid Sitemap XML");
    let locs: Vec<_> = sm_doc
        .descendants()
        .filter(|n| n.has_tag_name("loc"))
        .map(|n| n.text().unwrap())
        .collect();
    assert_eq!(locs.len(), 12); // 7 enabled static routes + 4 posts + /privacy
    assert!(!locs.contains(&"https://danielwirtz.com/newsletter"));
    assert_eq!(
        locs.iter()
            .filter(|&&l| l == "https://danielwirtz.com/about")
            .count(),
        1
    );
    assert!(locs.contains(&"https://danielwirtz.com/privacy"));
    assert!(!locs.iter().any(|l| l.contains("unpublished-draft-notes")));

    // OG PNG: published -> 1200x630 PNG, draft -> 404
    let (og_st, og_hdrs, og_bytes) = send_req(
        &app,
        Request::builder()
            .uri("/og/blog/designing-calm-systems")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(og_st, StatusCode::OK);
    assert_eq!(og_hdrs.get(header::CONTENT_TYPE).unwrap(), "image/png");
    let og_w = u32::from_be_bytes([og_bytes[16], og_bytes[17], og_bytes[18], og_bytes[19]]);
    let og_h = u32::from_be_bytes([og_bytes[20], og_bytes[21], og_bytes[22], og_bytes[23]]);
    assert_eq!((og_w, og_h), (1200, 630));

    let (og_draft_st, _, _) = get_text(&app, "/og/blog/unpublished-draft-notes").await;
    assert_eq!(og_draft_st, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn webhook_preserves_last_good_rss_on_db_error_and_scopes_cache_by_tags() {
    let (tmp, app, pool, _state) = setup_m2_app(Some("super-secret-123".into()), None, false).await;

    // 1. Warm RSS & OG cache
    let (st1, _, rss_initial) = get_text(&app, "/rss.xml").await;
    assert_eq!(st1, StatusCode::OK);
    assert!(rss_initial.contains("Designing Calm Systems"));

    let (og_st, _, _) = send_req(
        &app,
        Request::builder()
            .uri("/og/blog/designing-calm-systems")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(og_st, StatusCode::OK);

    let og_dir = tmp.path().join("og-cache");
    let og_png_count = || {
        std::fs::read_dir(&og_dir)
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("png"))
            .count()
    };
    assert_eq!(og_png_count(), 1);

    // 2. Scoped webhook for `content-tools` MUST NOT clear blog OG PNG cache
    let (st_tools, _, _) = send_req(
        &app,
        Request::builder()
            .method(Method::POST)
            .uri("/api/revalidate")
            .header("x-revalidate-secret", "super-secret-123")
            .body(Body::from(r#"{"tags":["content-tools"]}"#))
            .unwrap(),
    )
    .await;
    assert_eq!(st_tools, StatusCode::OK);
    assert_eq!(
        og_png_count(),
        1,
        "content-tools webhook must not clear blog OG cache"
    );

    // 3. Blog webhook clears OG PNG cache, and when DB subsequently fails, last-good RSS is STILL served!
    let (st_blog, _, _) = send_req(
        &app,
        Request::builder()
            .method(Method::POST)
            .uri("/api/revalidate")
            .header("x-revalidate-secret", "super-secret-123")
            .body(Body::from(r#"{"tags":["content-blog"]}"#))
            .unwrap(),
    )
    .await;
    assert_eq!(st_blog, StatusCode::OK);
    assert_eq!(
        og_png_count(),
        0,
        "content-blog webhook clears blog OG cache"
    );

    // Simulate DB failure right after webhook -> RSS MUST STILL return 200 with last-good feed!
    pool.close().await;
    let (st_after_err, _, rss_fallback) = get_text(&app, "/rss.xml").await;
    assert_eq!(st_after_err, StatusCode::OK);
    assert_eq!(rss_fallback, rss_initial);
}

#[tokio::test]
async fn atomic_publish_and_revalidate_guard_order_and_consistency() {
    let (tmp, app, pool, _state) = setup_m2_app(Some("super-secret-123".into()), None, false).await;

    // Wrong secret + oversized body -> 401 (auth runs BEFORE body limit)
    let big_body = "x".repeat(9000);
    let (st_unauth, hdrs_unauth, _) = send_req(
        &app,
        Request::builder()
            .method(Method::POST)
            .uri("/api/revalidate")
            .header("x-revalidate-secret", "wrong")
            .body(Body::from(big_body.clone()))
            .unwrap(),
    )
    .await;
    assert_eq!(st_unauth, StatusCode::UNAUTHORIZED);
    assert_eq!(hdrs_unauth.get(header::CACHE_CONTROL).unwrap(), "no-store");

    // Valid secret + oversized body -> 413
    let (st_big, hdrs_big, _) = send_req(
        &app,
        Request::builder()
            .method(Method::POST)
            .uri("/api/revalidate")
            .header("authorization", "Bearer super-secret-123")
            .body(Body::from(big_body))
            .unwrap(),
    )
    .await;
    assert_eq!(st_big, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(hdrs_big.get(header::CACHE_CONTROL).unwrap(), "no-store");

    // Valid update + POST /api/revalidate reflects simultaneously across all outputs
    let (_, _, og_before) = send_req(
        &app,
        Request::builder()
            .uri("/og/blog/designing-calm-systems")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    let mut good_json: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(repo_root().join("baseline/fixtures/fixtures.json")).unwrap(),
    )
    .unwrap();
    good_json["posts"][0]["title"] = serde_json::Value::String("Designing Calm Systems V2".into());
    let good_path = tmp.path().join("good-fixtures.json");
    std::fs::write(&good_path, serde_json::to_string(&good_json).unwrap()).unwrap();
    import_fixtures(
        &pool,
        &good_path,
        &repo_root().join("baseline/fixtures/media"),
        &tmp.path().join("media"),
    )
    .await
    .unwrap();

    let (st_ok, hdrs_ok, _) = send_req(
        &app,
        Request::builder()
            .method(Method::POST)
            .uri("/api/revalidate")
            .header("x-revalidate-secret", "super-secret-123")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st_ok, StatusCode::OK);
    assert_eq!(hdrs_ok.get(header::CACHE_CONTROL).unwrap(), "no-store");

    let (_, _, rss_xml) = get_text(&app, "/rss.xml").await;
    let (_, _, og_after) = send_req(
        &app,
        Request::builder()
            .uri("/og/blog/designing-calm-systems")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert!(rss_xml.contains("Designing Calm Systems V2"));
    assert_ne!(og_before, og_after);

    // Rate limit kicks in after 30 requests / minute -> 429 before auth
    for _ in 0..27 {
        let _ = send_req(
            &app,
            Request::builder()
                .method(Method::POST)
                .uri("/api/revalidate")
                .header("x-revalidate-secret", "super-secret-123")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    }
    let (st_429, hdrs_429, _) = send_req(
        &app,
        Request::builder()
            .method(Method::POST)
            .uri("/api/revalidate")
            .header("x-revalidate-secret", "wrong-secret-after-limit")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st_429, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(hdrs_429.get(header::CACHE_CONTROL).unwrap(), "no-store");
}
