use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::routing::post;
use http_body_util::BodyExt;
use site_server::admin::create_or_update_admin_user;
use site_server::backup::{backup_site, restore_site, sha256_file, verify_restored_volume};
use site_server::config::AppConfig;
use site_server::db::{connect_and_migrate, connect_existing_no_migrate};
use site_server::og::OgRenderer;
use site_server::profile::SiteProfile;
use site_server::{AppState, build_router};
use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tower::ServiceExt;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn copy_dir_recursive(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if src_path.is_dir() {
            copy_dir_recursive(&src_path, &dst_path);
        } else {
            fs::copy(&src_path, &dst_path).unwrap();
        }
    }
}

/// Builds a clean personal-release bundle matching Dockerfile (`RELEASE_PROFILE=personal`).
fn prepare_personal_release_bundle(tmp: &Path) -> (PathBuf, PathBuf) {
    let root = repo_root();
    let data_dir = tmp.join("personal-data");
    let static_dir = tmp.join("personal-static");
    copy_dir_recursive(&root.join("personal-release/data"), &data_dir);

    for shared in ["css", "fonts", "js"] {
        copy_dir_recursive(&root.join("static").join(shared), &static_dir.join(shared));
    }
    fs::copy(
        root.join("static/lightswitch.mp3"),
        static_dir.join("lightswitch.mp3"),
    )
    .unwrap();
    copy_dir_recursive(&root.join("personal-release/static"), &static_dir);

    (data_dir, static_dir)
}

fn make_config(
    tmp: &Path,
    data_dir: PathBuf,
    static_dir: PathBuf,
    db_url: String,
    site_url: &str,
) -> AppConfig {
    let root = repo_root();
    let media_dir = tmp.join("media");
    let og_cache_dir = tmp.join("og-cache");
    fs::create_dir_all(&media_dir).unwrap();
    fs::create_dir_all(&og_cache_dir).unwrap();
    AppConfig {
        host: "127.0.0.1".into(),
        port: 0,
        database_url: db_url,
        site_url: site_url.into(),
        media_dir,
        templates_dir: root.join("templates"),
        static_dir,
        static_override_dir: None,
        data_dir,
        assets_dir: root.join("assets"),
        og_cache_dir,
        revalidate_secret: Some("m5-test-secret".into()),
        openlibrary_base_url: None,
        allow_loopback_upstream: true,
        trusted_proxy_cidrs: vec![],
        buttondown_api_key: None,
        buttondown_api_url: "https://api.buttondown.email".into(),
        admin_totp_key: None,
        media_max_concurrent: 2,
    }
}

async fn send_get(app: &Router, uri: &str) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let req = Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = resp
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    (status, headers, bytes)
}

#[tokio::test]
async fn m5_personal_profile_has_zero_old_owner_traces_and_distinct_assets() {
    let tmp = TempDir::new().unwrap();
    let (data_dir, static_dir) = prepare_personal_release_bundle(tmp.path());
    let db_path = tmp.path().join("personal.db");
    let db_url = format!("sqlite://{}", db_path.display());

    let pool = connect_and_migrate(&db_url).await.unwrap();
    sqlx::query(
        r#"
        INSERT INTO contents (
            id, kind, slug, title, description, status, published_at, modified_at,
            is_featured, show_navigation, body_blocks_json, body_html
        ) VALUES (
            'post-hello', 'post', 'hello-personal', 'Hello Personal Site',
            'First note on the clean personal profile.', 'published',
            '2026-05-01T10:00:00Z', '2026-05-01T10:00:00Z',
            0, 1, '[{"type":"paragraph","text":"Welcome to my independent site."}]',
            '<p>Welcome to my independent site.</p>'
        )
        "#,
    )
    .execute(&pool)
    .await
    .unwrap();

    let cfg = make_config(
        tmp.path(),
        data_dir,
        static_dir,
        db_url,
        "https://personal.example",
    );
    let state = Arc::new(AppState::new(cfg, pool).unwrap());
    let app = build_router(state.clone());

    let (_, _, home) = send_get(&app, "/").await;
    let home = String::from_utf8(home).unwrap();
    assert!(!home.contains("href=\"/privacy\""));
    assert!(!home.contains("data-subscribe-form"));
    assert_eq!(send_get(&app, "/privacy").await.0, StatusCode::NOT_FOUND);
    assert_eq!(send_get(&app, "/newsletter").await.0, StatusCode::NOT_FOUND);
    let request = Request::post("/api/addSubscriber")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        app.clone().oneshot(request).await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
    let (_, _, sitemap) = send_get(&app, "/sitemap.xml").await;
    assert!(!String::from_utf8(sitemap).unwrap().contains("/newsletter"));

    let forbidden = [
        "daniel",
        "wirtz",
        "wirtzdan",
        "giving what we can",
        "ucje_bqmr6f45x0auii7iova",
        "impact-site-verification",
        "alex nguyen",
    ];

    let text_routes = [
        "/",
        "/about",
        "/blog",
        "/blog/hello-personal",
        "/books",
        "/tools",
        "/bookmarks",
        "/photos",
        "/rss.xml",
        "/sitemap.xml",
        "/robots.txt",
        "/site.webmanifest",
        "/static/favicons/site.webmanifest",
        "/admin/login",
    ];

    for route in text_routes {
        let (status, headers, bytes) = send_get(&app, route).await;
        assert_eq!(status, StatusCode::OK, "Expected 200 for {route}");
        let body = String::from_utf8_lossy(&bytes).to_lowercase();
        for needle in forbidden {
            assert!(
                !body.contains(needle),
                "Found forbidden trace '{needle}' in response body of {route}"
            );
        }
        for (k, v) in &headers {
            let val = v.to_str().unwrap_or("").to_lowercase();
            for needle in forbidden {
                assert!(
                    !val.contains(needle),
                    "Found forbidden trace '{needle}' in header {k} of {route}"
                );
            }
        }
    }

    // Both manifest endpoints must serve the dynamic personal manifest
    for manifest_route in ["/site.webmanifest", "/static/favicons/site.webmanifest"] {
        let (st, _, bytes) = send_get(&app, manifest_route).await;
        assert_eq!(st, StatusCode::OK);
        let manifest: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(manifest["name"], state.profile.site_name);
        assert_eq!(manifest["short_name"], state.profile.short_name);
    }

    // Verify OG card SVG + PNG endpoint use the personal host
    let svg =
        OgRenderer::build_blog_card_svg("Hello Personal Site", &state.config.site_host_display());
    assert!(svg.contains("personal.example"));
    for needle in forbidden {
        assert!(
            !svg.to_lowercase().contains(needle),
            "Found forbidden trace '{needle}' in OG SVG"
        );
    }

    let (og_status, og_headers, og_bytes) = send_get(&app, "/og/blog/hello-personal").await;
    assert_eq!(og_status, StatusCode::OK);
    assert_eq!(og_headers.get(header::CONTENT_TYPE).unwrap(), "image/png");
    assert!(og_bytes.starts_with(b"\x89PNG\r\n\x1a\n"));

    // Verify NO personal binary asset shares SHA-256 with legacy owner's static assets
    let legacy_static = repo_root().join("static");
    let legacy_files = [
        "avatar-small.jpg",
        "images/banner.jpg",
        "newsletter-logo.png",
        "favicons/favicon.ico",
        "favicons/favicon-16x16.png",
        "favicons/favicon-32x32.png",
        "favicons/apple-touch-icon.png",
        "favicons/android-chrome-192x192.png",
        "favicons/android-chrome-512x512.png",
    ];
    let mut legacy_hashes = HashSet::new();
    for rel in legacy_files {
        let (hash, _) = sha256_file(&legacy_static.join(rel)).unwrap();
        legacy_hashes.insert(hash);
    }

    let served_asset_routes = [
        "/avatar-small.jpg",
        "/favicon.ico",
        "/static/images/banner.jpg",
        "/static/newsletter-logo.png",
        "/static/favicons/favicon.ico",
        "/static/favicons/favicon-16x16.png",
        "/static/favicons/favicon-32x32.png",
        "/static/favicons/apple-touch-icon.png",
        "/static/favicons/android-chrome-192x192.png",
        "/static/favicons/android-chrome-512x512.png",
    ];
    for route in served_asset_routes {
        let (st, _, bytes) = send_get(&app, route).await;
        assert_eq!(st, StatusCode::OK, "Expected 200 for asset {route}");
        let mut hasher = sha2::Sha256::new();
        use sha2::Digest;
        hasher.update(&bytes);
        let digest = hex::encode(hasher.finalize());
        assert!(
            !legacy_hashes.contains(&digest),
            "Personal release asset {route} has identical SHA-256 ({digest}) to legacy owner asset!"
        );
    }

    // Legacy company logos must not exist in personal-release bundle
    let (legacy_logo_status, _, _) =
        send_get(&app, "/static/images/companies/crisp-studio.jpg").await;
    assert_eq!(legacy_logo_status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn m5_feature_flags_disable_optional_routes_newsletter_forms_and_api() {
    let tmp = TempDir::new().unwrap();
    let (data_dir, static_dir) = prepare_personal_release_bundle(tmp.path());

    // Disable books, photos, newsletter
    let profile_path = data_dir.join("site.json");
    let mut profile: SiteProfile =
        serde_json::from_str(&fs::read_to_string(&profile_path).unwrap()).unwrap();
    profile.features.books = false;
    profile.features.photos = false;
    profile.features.newsletter = false;
    fs::write(
        &profile_path,
        serde_json::to_string_pretty(&profile).unwrap(),
    )
    .unwrap();

    // Start a mock Buttondown server to prove 0 upstream calls happen when newsletter=false
    let upstream_calls = Arc::new(AtomicUsize::new(0));
    let calls_clone = upstream_calls.clone();
    let mock_app = Router::new().route(
        "/v1/subscribers",
        post(move || {
            let c = calls_clone.clone();
            async move {
                c.fetch_add(1, Ordering::SeqCst);
                StatusCode::CREATED
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = listener.local_addr().unwrap();
    let mock_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, mock_app).await;
    });

    let db_path = tmp.path().join("flags.db");
    let db_url = format!("sqlite://{}", db_path.display());
    let pool = connect_and_migrate(&db_url).await.unwrap();
    sqlx::query(
        r#"
        INSERT INTO contents (
            id, kind, slug, title, description, status, published_at, modified_at,
            is_featured, show_navigation, body_blocks_json, body_html
        ) VALUES (
            'p-flag', 'post', 'flag-check-post', 'Flag Check Post',
            'Verify newsletter form is hidden.', 'published',
            '2026-05-01T10:00:00Z', '2026-05-01T10:00:00Z',
            0, 1, '[{"type":"paragraph","text":"Body text."}]',
            '<p>Body text.</p>'
        )
        "#,
    )
    .execute(&pool)
    .await
    .unwrap();

    let mut cfg = make_config(
        tmp.path(),
        data_dir,
        static_dir,
        db_url,
        "https://personal.example",
    );
    cfg.buttondown_api_key = Some("test-api-key".into());
    cfg.buttondown_api_url = format!("http://{mock_addr}/v1/subscribers");

    let state = Arc::new(AppState::new(cfg, pool).unwrap());
    let app = build_router(state);

    for disabled in ["/books", "/photos", "/newsletter"] {
        let (status, _, _) = send_get(&app, disabled).await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "Disabled route {disabled} should return 404"
        );
    }

    // Home, Blog index, and Blog post must NOT render newsletter subscribe forms
    for page in ["/", "/blog", "/blog/flag-check-post"] {
        let (st, _, bytes) = send_get(&app, page).await;
        assert_eq!(st, StatusCode::OK, "Expected 200 for {page}");
        let html = String::from_utf8(bytes).unwrap();
        assert!(
            !html.contains("/api/addSubscriber") && !html.contains("data-subscribe-form"),
            "Page {page} must not render newsletter signup form when features.newsletter=false"
        );
    }

    // POST /api/addSubscriber must return 404 and make 0 calls to mock Buttondown
    let sub_req = Request::builder()
        .method("POST")
        .uri("/api/addSubscriber")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"email":"reader@example.com"}"#))
        .unwrap();
    let sub_resp = app.clone().oneshot(sub_req).await.unwrap();
    assert_eq!(sub_resp.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        upstream_calls.load(Ordering::SeqCst),
        0,
        "Buttondown must never be called when features.newsletter=false"
    );

    let (sm_status, _, sm_bytes) = send_get(&app, "/sitemap.xml").await;
    assert_eq!(sm_status, StatusCode::OK);
    let sitemap = String::from_utf8(sm_bytes).unwrap();
    for absent in ["/books", "/photos", "/newsletter"] {
        assert!(
            !sitemap.contains(absent),
            "Disabled route {absent} must not appear in sitemap.xml"
        );
    }
    assert!(sitemap.contains("https://personal.example/about"));
    assert!(sitemap.contains("https://personal.example/blog"));

    mock_handle.abort();
}

#[tokio::test]
async fn m5_backup_rejects_missing_db_and_missing_media_and_allows_empty_media_site() {
    let tmp = TempDir::new().unwrap();

    // 1. Non-existent DB URL must fail to open (never create/migrate silently)
    let missing_db = tmp.path().join("does-not-exist/site.db");
    let missing_url = format!("sqlite://{}", missing_db.display());
    assert!(
        connect_existing_no_migrate(&missing_url, false)
            .await
            .is_err(),
        "connect_existing_no_migrate must fail when DB does not exist"
    );
    assert!(
        !missing_db.exists(),
        "connect_existing_no_migrate must not create missing DB file"
    );

    // 2. Valid new site with 0 media_assets rows MUST back up cleanly
    let valid_db = tmp.path().join("valid-empty.db");
    let valid_url = format!("sqlite://{}", valid_db.display());
    let pool = connect_and_migrate(&valid_url).await.unwrap();
    let empty_media_dir = tmp.path().join("empty-media");
    fs::create_dir_all(&empty_media_dir).unwrap();

    let zero_backup_dir = tmp.path().join("backup-zero-media");
    let manifest = backup_site(&pool, &empty_media_dir, &zero_backup_dir)
        .await
        .unwrap();
    assert_eq!(manifest.media_files.len(), 0);
    assert!(manifest.schema_version >= 3);

    // 3. DB referencing a media file that is missing on disk MUST fail backup
    let fake_sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    sqlx::query(
        "INSERT INTO media_assets (id, sha256, storage_path, mime_type, width, height, created_at) \
         VALUES ('m-missing', ?, 'missing.png', 'image/png', 1, 1, '2026-05-02T09:00:00Z')",
    )
    .bind(fake_sha)
    .execute(&pool)
    .await
    .unwrap();

    let broken_backup_dir = tmp.path().join("backup-missing-media");
    let err = backup_site(&pool, &empty_media_dir, &broken_backup_dir)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("missing on disk"),
        "Unexpected error: {err}"
    );
    assert!(
        !broken_backup_dir.join("manifest.json").exists(),
        "Failed backup must not leave manifest.json behind"
    );
    assert!(
        !broken_backup_dir.join("site.db").exists(),
        "Failed backup must not leave partial site.db behind"
    );

    // 4. DB referencing a media file whose disk contents don't match DB SHA-256 MUST fail backup
    fs::write(empty_media_dir.join("missing.png"), b"wrong-bytes").unwrap();
    let mismatch_backup_dir = tmp.path().join("backup-mismatch-media");
    let err2 = backup_site(&pool, &empty_media_dir, &mismatch_backup_dir)
        .await
        .unwrap_err();
    assert!(
        err2.to_string().contains("SHA-256 mismatch"),
        "Unexpected error: {err2}"
    );
    assert!(!mismatch_backup_dir.join("manifest.json").exists());
}

#[tokio::test]
async fn m5_online_backup_and_verified_restore_roundtrip_and_failure_safety() {
    let src_tmp = TempDir::new().unwrap();
    let (data_dir, static_dir) = prepare_personal_release_bundle(src_tmp.path());
    let src_db = src_tmp.path().join("site.db");
    let src_db_url = format!("sqlite://{}", src_db.display());
    let src_media_dir = src_tmp.path().join("media");
    fs::create_dir_all(&src_media_dir).unwrap();

    let pool = connect_and_migrate(&src_db_url).await.unwrap();
    create_or_update_admin_user(&pool, "alex", "super-secret-pass")
        .await
        .unwrap();

    let media_bytes = b"sample-media-payload-for-backup-test";
    let mut hasher = sha2::Sha256::new();
    use sha2::Digest;
    hasher.update(media_bytes);
    let sha256 = hex::encode(hasher.finalize());
    let media_filename = format!("{sha256}.bin");
    fs::write(src_media_dir.join(&media_filename), media_bytes).unwrap();

    sqlx::query(
        "INSERT INTO media_assets (id, sha256, storage_path, mime_type, width, height, created_at) \
         VALUES ('m1', ?, ?, 'application/octet-stream', 1, 1, '2026-05-02T09:00:00Z')",
    )
    .bind(&sha256)
    .bind(&media_filename)
    .execute(&pool)
    .await
    .unwrap();

    sqlx::query(
        r#"
        INSERT INTO contents (
            id, kind, slug, title, description, status, published_at, modified_at,
            is_featured, show_navigation, cover_media_id, body_blocks_json, body_html
        ) VALUES (
            'p1', 'post', 'backup-drill-post', 'Backup Drill Post',
            'Verifying online VACUUM INTO backup.', 'published',
            '2026-05-02T09:00:00Z', '2026-05-02T09:00:00Z',
            0, 1, 'm1', '[{"type":"paragraph","text":"Restored cleanly."}]',
            '<p>Restored cleanly.</p>'
        )
        "#,
    )
    .execute(&pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO book_suggestions (id, title, author, message, created_at) \
         VALUES ('s1', 'The Pragmatic Programmer', 'Andy Hunt', 'Classic', '2026-05-02T09:05:00Z')",
    )
    .execute(&pool)
    .await
    .unwrap();

    // Run online backup while pool is active
    let backup_tmp = TempDir::new().unwrap();
    let backup_dir = backup_tmp.path().join("snap-01");
    let manifest = backup_site(&pool, &src_media_dir, &backup_dir)
        .await
        .unwrap();
    assert_eq!(manifest.format_version, 1);
    assert!(manifest.schema_version >= 3);
    assert_eq!(manifest.media_files.len(), 1);
    assert_eq!(manifest.media_files[0].path, media_filename);

    // 1. Restore onto an EXISTING (non-empty) volume MUST fail and preserve existing data
    let existing_err = restore_site(&backup_dir, &src_db, &src_media_dir)
        .await
        .unwrap_err();
    assert!(
        existing_err.to_string().contains("already exists"),
        "Expected refusal on non-empty target, got: {existing_err}"
    );

    // 2. Restore where media copy fails (read-only media target dir) MUST fail without creating DB
    let ro_tmp = TempDir::new().unwrap();
    let ro_media_dir = ro_tmp.path().join("ro-media");
    fs::create_dir_all(&ro_media_dir).unwrap();
    fs::set_permissions(&ro_media_dir, fs::Permissions::from_mode(0o555)).unwrap();
    let ro_db_path = ro_tmp.path().join("should-not-be-created.db");
    let media_fail = restore_site(&backup_dir, &ro_db_path, &ro_media_dir).await;
    // Restore permissions before assertions so TempDir cleans up cleanly
    let _ = fs::set_permissions(&ro_media_dir, fs::Permissions::from_mode(0o755));
    assert!(
        media_fail.is_err(),
        "Restore must fail when media directory is not writable"
    );
    assert!(
        !ro_db_path.exists(),
        "Restore must NEVER create target DB if media copy failed"
    );

    // 3. Restore onto a brand-new clean empty volume MUST succeed and pass verify_restored_volume
    let dst_tmp = TempDir::new().unwrap();
    let dst_db = dst_tmp.path().join("restored.db");
    let dst_media = dst_tmp.path().join("media");
    let report = restore_site(&backup_dir, &dst_db, &dst_media)
        .await
        .unwrap();
    assert_eq!(report.media_files_restored, 1);
    verify_restored_volume(&dst_db, &dst_media).await.unwrap();

    // Open restored DB and serve through full router
    let dst_db_url = format!("sqlite://{}", dst_db.display());
    let dst_pool = connect_and_migrate(&dst_db_url).await.unwrap();
    let dst_cfg = AppConfig {
        media_dir: dst_media.clone(),
        ..make_config(
            dst_tmp.path(),
            data_dir,
            static_dir,
            dst_db_url,
            "https://personal.example",
        )
    };
    let dst_state = Arc::new(AppState::new(dst_cfg, dst_pool.clone()).unwrap());
    let dst_app = build_router(dst_state);

    let (post_status, _, post_body) = send_get(&dst_app, "/blog/backup-drill-post").await;
    assert_eq!(post_status, StatusCode::OK);
    assert!(String::from_utf8_lossy(&post_body).contains("Restored cleanly."));

    let (media_status, _, restored_media) = send_get(&dst_app, &format!("/media/{sha256}")).await;
    assert_eq!(media_status, StatusCode::OK);
    assert_eq!(restored_media, media_bytes);

    let suggestion_count: (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM book_suggestions WHERE title = 'The Pragmatic Programmer'",
    )
    .fetch_one(&dst_pool)
    .await
    .unwrap();
    assert_eq!(suggestion_count.0, 1);

    // 4. Verify tamper detection: corrupt backup DB and ensure restore_site rejects it cleanly
    let corrupted_tmp = TempDir::new().unwrap();
    fs::write(backup_dir.join("site.db"), b"corrupted-bytes").unwrap();
    let err = restore_site(
        &backup_dir,
        &corrupted_tmp.path().join("should-not-exist.db"),
        &corrupted_tmp.path().join("media"),
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string().contains("checksum mismatch"),
        "Unexpected error: {err}"
    );
    assert!(!corrupted_tmp.path().join("should-not-exist.db").exists());
}

#[tokio::test]
async fn m5_backup_preserves_existing_target_media_and_restore_stages_before_publish() {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("site.db");
    let db_url = format!("sqlite://{}", db_path.display());
    let media_dir = tmp.path().join("media");
    fs::create_dir_all(&media_dir).unwrap();

    let pool = connect_and_migrate(&db_url).await.unwrap();
    let fake_sha = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    sqlx::query(
        "INSERT INTO media_assets (id, sha256, storage_path, mime_type, width, height, created_at) \
         VALUES ('m-missing', ?, 'missing.png', 'image/png', 1, 1, '2026-05-02T09:00:00Z')",
    )
    .bind(fake_sha)
    .execute(&pool)
    .await
    .unwrap();

    // 1. Pre-existing non-empty backup target with media/ must be refused and NEVER deleted
    let existing_target = tmp.path().join("existing-backup");
    let existing_media = existing_target.join("media");
    fs::create_dir_all(&existing_media).unwrap();
    let sentinel = existing_media.join("keep-me.txt");
    fs::write(&sentinel, b"do-not-delete").unwrap();

    let err = backup_site(&pool, &media_dir, &existing_target)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("not empty"),
        "Expected refusal for non-empty target, got: {err}"
    );
    assert_eq!(
        fs::read(&sentinel).unwrap(),
        b"do-not-delete",
        "Pre-existing media files in target directory must never be deleted"
    );

    // 2. Restore with valid manifest checksums but DB referencing missing media MUST fail during
    // staging verification without creating target_db_path or leaving files in target_media_dir.
    let bad_backup = tmp.path().join("bad-backup");
    fs::create_dir_all(bad_backup.join("media")).unwrap();
    let bad_db_src = bad_backup.join("site.db");
    let bad_db_str = bad_db_src.to_str().unwrap();
    sqlx::query("VACUUM INTO ?")
        .bind(bad_db_str)
        .execute(&pool)
        .await
        .unwrap();
    let (db_sha, db_bytes) = sha256_file(&bad_db_src).unwrap();
    let manifest_json = serde_json::json!({
        "format_version": 1,
        "created_at": "2026-05-02T09:00:00Z",
        "schema_version": 3,
        "database": {
            "path": "site.db",
            "sha256": db_sha,
            "bytes": db_bytes
        },
        "media_files": []
    });
    fs::write(
        bad_backup.join("manifest.json"),
        serde_json::to_string_pretty(&manifest_json).unwrap(),
    )
    .unwrap();

    let target_tmp = TempDir::new().unwrap();
    let target_db = target_tmp.path().join("site.db");
    let target_media = target_tmp.path().join("media");
    let restore_err = restore_site(&bad_backup, &target_db, &target_media)
        .await
        .unwrap_err();
    assert!(
        restore_err.to_string().contains("missing media file"),
        "Unexpected restore error: {restore_err}"
    );
    assert!(
        !target_db.exists(),
        "Failed staged restore must NOT leave target DB behind"
    );
    assert!(
        !target_media.exists(),
        "Failed staged restore must NOT leave target media directory behind"
    );
}

#[tokio::test]
async fn m5_static_override_dir_serves_personal_assets_and_falls_back_to_shared_static() {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("overlay.db");
    let db_url = format!("sqlite://{}", db_path.display());
    let pool = connect_and_migrate(&db_url).await.unwrap();

    let root = repo_root();
    let cfg = AppConfig {
        static_override_dir: Some(root.join("personal-release/static")),
        ..make_config(
            tmp.path(),
            root.join("personal-release/data"),
            root.join("static"),
            db_url,
            "http://127.0.0.1:3100",
        )
    };
    let state = Arc::new(AppState::new(cfg, pool).unwrap());
    let app = build_router(state);

    // Personal avatar and banner come from personal-release/static
    let expected_avatar = fs::read(root.join("personal-release/static/avatar-small.jpg")).unwrap();
    let (st, _, served_avatar) = send_get(&app, "/avatar-small.jpg").await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(served_avatar, expected_avatar);

    let expected_banner = fs::read(root.join("personal-release/static/images/banner.jpg")).unwrap();
    let (st, _, served_banner) = send_get(&app, "/static/images/banner.jpg").await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(served_banner, expected_banner);

    // Shared CSS and JS still fall back cleanly to static/
    let (st, _, css) = send_get(&app, "/static/css/site.css").await;
    assert_eq!(st, StatusCode::OK);
    assert!(!css.is_empty());
    let (st, _, js) = send_get(&app, "/static/js/site.js").await;
    assert_eq!(st, StatusCode::OK);
    assert!(!js.is_empty());
}
