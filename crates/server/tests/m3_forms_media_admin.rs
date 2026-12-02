use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use axum::routing::post;
use http_body_util::BodyExt;
use image::codecs::jpeg::JpegEncoder;
use image::{ColorType, RgbImage};
use img_parts::jpeg::{Jpeg, JpegSegment, markers};
use img_parts::{Bytes, ImageEXIF, ImageICC};
use serde_json::{Value, json};
use sqlx::SqlitePool;
use sqlx::migrate::Migrator;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tempfile::TempDir;
use tokio::net::TcpListener;
use totp_rs::{Algorithm, Secret, TOTP};
use tower::ServiceExt;

use site_server::admin::create_or_update_admin_user;
use site_server::config::{AppConfig, parse_totp_key, parse_trusted_proxy_cidrs};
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

async fn setup_m3_app(
    buttondown_api_key: Option<String>,
    buttondown_api_url: String,
    trusted_proxy_cidrs: &str,
) -> (TempDir, Router, SqlitePool, Arc<AppState>) {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("m3.db");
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
        revalidate_secret: Some("m3-secret".into()),
        openlibrary_base_url: None,
        allow_loopback_upstream: true,
        trusted_proxy_cidrs: parse_trusted_proxy_cidrs(trusted_proxy_cidrs),
        buttondown_api_key,
        buttondown_api_url,
        admin_totp_key: parse_totp_key("m3-test-totp-encryption-key-secret"),
        media_max_concurrent: 2,
    };

    let state = Arc::new(AppState::new(config, pool.clone()).unwrap());
    let router = build_router(state.clone());
    (tmp, router, pool, state)
}

async fn send(app: &Router, req: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let bytes = res.into_body().collect().await.unwrap().to_bytes().to_vec();
    (status, headers, bytes)
}

fn post_json_from(
    uri: &str,
    peer_ip: Ipv4Addr,
    extra_headers: &[(&str, &str)],
    body: String,
) -> Request<Body> {
    let mut builder = Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json");
    for (k, v) in extra_headers {
        builder = builder.header(*k, *v);
    }
    let mut req = builder.body(Body::from(body)).unwrap();
    req.extensions_mut()
        .insert(ConnectInfo(SocketAddr::new(IpAddr::V4(peer_ip), 42424)));
    req
}

fn extract_cookie(headers: &HeaderMap) -> Option<String> {
    for val in headers.get_all(header::SET_COOKIE) {
        if let Ok(s) = val.to_str()
            && let Some(first) = s.split(';').next()
            && first.starts_with("admin_session=")
        {
            return Some(first.to_string());
        }
    }
    None
}

fn extract_input_value(html: &str, name: &str) -> Option<String> {
    let needle = format!("name=\"{name}\"");
    let pos = html.find(&needle)?;
    let rest = &html[pos..];
    let v_pos = rest.find("value=\"")?;
    let val_start = &rest[v_pos + 7..];
    let end = val_start.find('"')?;
    Some(val_start[..end].to_string())
}

fn build_portrait_exif_jpeg() -> Vec<u8> {
    let img = RgbImage::from_pixel(64, 32, image::Rgb([30, 120, 200]));
    let mut raw_jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut raw_jpeg, 90)
        .encode(img.as_raw(), 64, 32, ColorType::Rgb8.into())
        .unwrap();

    // Big-endian TIFF EXIF with Orientation=6 (rotate 90 CW -> 32x64)
    let mut tiff = Vec::new();
    tiff.extend_from_slice(b"MM");
    tiff.extend_from_slice(&42u16.to_be_bytes());
    tiff.extend_from_slice(&8u32.to_be_bytes());
    tiff.extend_from_slice(&1u16.to_be_bytes());
    tiff.extend_from_slice(&0x0112u16.to_be_bytes());
    tiff.extend_from_slice(&3u16.to_be_bytes());
    tiff.extend_from_slice(&1u32.to_be_bytes());
    tiff.extend_from_slice(&6u16.to_be_bytes());
    tiff.extend_from_slice(&0u16.to_be_bytes());
    tiff.extend_from_slice(&0u32.to_be_bytes());

    let mut jpeg = Jpeg::from_bytes(Bytes::from(raw_jpeg)).unwrap();
    jpeg.set_exif(Some(Bytes::from(tiff)));
    let mut xmp = b"http://ns.adobe.com/xap/1.0/\0".to_vec();
    xmp.extend_from_slice(b"<x:xmpmeta>PrivateCameraSerial-999</x:xmpmeta>");
    jpeg.segments_mut().insert(
        1,
        JpegSegment::new_with_contents(markers::APP1, Bytes::from(xmp)),
    );
    jpeg.set_icc_profile(Some(Bytes::from_static(b"DISPLAY_P3_ICC_SAMPLE_PAYLOAD")));

    let mut out = Vec::new();
    jpeg.encoder().write_to(&mut out).unwrap();
    out
}

#[tokio::test]
async fn migration_upgrade_0001_0002_to_0003_preserves_existing_data() {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("upgrade.db");
    let db_url = format!("sqlite://{}?mode=rwc", db_path.display());

    // Stage 1: apply only 0001 and 0002 migrations
    let stage_dir = tmp.path().join("m12_migrations");
    std::fs::create_dir_all(&stage_dir).unwrap();
    for file in ["0001_initial.sql", "0002_catalogs.sql"] {
        std::fs::copy(
            repo_root().join("migrations").join(file),
            stage_dir.join(file),
        )
        .unwrap();
    }
    let opts = SqliteConnectOptions::from_str(&db_url)
        .unwrap()
        .create_if_missing(true);
    let old_pool = SqlitePoolOptions::new()
        .max_connections(2)
        .connect_with(opts)
        .await
        .unwrap();
    Migrator::new(stage_dir.as_path())
        .await
        .unwrap()
        .run(&old_pool)
        .await
        .unwrap();

    sqlx::query(
        "INSERT INTO contents (id, kind, slug, title, status, body_blocks_json, body_html) \
         VALUES ('pre-m3', 'post', 'pre-m3-post', 'Pre-M3 Post', 'published', '[]', '<p>Keep me</p>')",
    )
    .execute(&old_pool)
    .await
    .unwrap();
    old_pool.close().await;

    // Stage 2: run full migrations (0003_m3_forms_and_admin.sql)
    let pool = connect_and_migrate(&db_url).await.unwrap();
    let (title,): (String,) = sqlx::query_as("SELECT title FROM contents WHERE id = 'pre-m3'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(title, "Pre-M3 Post");

    // New M3 tables are usable
    let user_id = create_or_update_admin_user(&pool, "owner", "super-secret-pass")
        .await
        .unwrap();
    assert!(!user_id.is_empty());
    sqlx::query(
        "INSERT INTO book_suggestions (id, title, author, message, created_at) \
         VALUES ('s1', 'Design Systems', 'Alla', 'Great read', '2026-11-06T12:00:00Z')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM book_suggestions")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 1);
}

#[tokio::test]
async fn newsletter_page_and_add_subscriber_guard_order_and_trusted_proxy_ip() {
    // Mock Buttondown API server
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_clone = calls.clone();
    let mock_router = Router::new().route(
        "/v1/subscribers",
        post(move |headers: HeaderMap, body: String| {
            let calls = calls_clone.clone();
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                let auth = headers
                    .get(header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                if auth != "Token test-bd-key" {
                    return (StatusCode::UNAUTHORIZED, "bad auth");
                }
                if body.contains("upstream-fail@example.com") {
                    return (StatusCode::INTERNAL_SERVER_ERROR, "upstream error");
                }
                (StatusCode::CREATED, "{\"id\":\"sub_123\"}")
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, mock_router).await;
    });

    let (_tmp, app, _pool, _state) = setup_m3_app(
        Some("test-bd-key".into()),
        format!("http://{addr}/v1/subscribers"),
        "127.0.0.1/32,::1/128",
    )
    .await;

    // 1. /newsletter SSR page
    let (st, _, html_bytes) = send(
        &app,
        Request::builder()
            .uri("/newsletter")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let html = String::from_utf8_lossy(&html_bytes);
    assert!(html.contains("Newsletter"));
    assert!(html.contains("see how it looks first"));
    assert!(html.contains("buttondown.email"));

    // 2. Oversized payload (> 16 KiB) without Content-Length -> 413
    let huge = format!(
        "{{\"email\":\"a@b.com\",\"pad\":\"{}\"}}",
        "x".repeat(17_000)
    );
    let (st, headers, _) = send(
        &app,
        post_json_from(
            "/api/addSubscriber",
            Ipv4Addr::new(198, 51, 100, 10),
            &[],
            huge,
        ),
    )
    .await;
    assert_eq!(st, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");

    // 3. Invalid JSON / non-object -> 400
    let (st, _, body) = send(
        &app,
        post_json_from(
            "/api/addSubscriber",
            Ipv4Addr::new(198, 51, 100, 10),
            &[],
            "[]".into(),
        ),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let parsed: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(parsed["error"], "Invalid request.");

    // 4. Untrusted peer cannot spoof X-Forwarded-For to bypass 5/10m rate limit
    let untrusted_peer = Ipv4Addr::new(203, 0, 113, 55);
    for i in 0..5 {
        let spoof_ip = format!("198.51.100.{}", 100 + i);
        let (st, headers, _) = send(
            &app,
            post_json_from(
                "/api/addSubscriber",
                untrusted_peer,
                &[("x-forwarded-for", &spoof_ip)],
                json!({ "email": format!("user{i}@example.com") }).to_string(),
            ),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED);
        assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
    }
    // 6th request from same untrusted peer with DIFFERENT spoofed XFF must still be rate-limited!
    let (st, _, _) = send(
        &app,
        post_json_from(
            "/api/addSubscriber",
            untrusted_peer,
            &[("x-forwarded-for", "198.51.100.250")],
            json!({ "email": "user6@example.com" }).to_string(),
        ),
    )
    .await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(calls.load(Ordering::SeqCst), 5);

    // 5. Guard order: Honeypot runs BEFORE rate limit -> even rate-limited IP gets fake 201 and 0 upstream calls
    let (st, _, _) = send(
        &app,
        post_json_from(
            "/api/addSubscriber",
            untrusted_peer,
            &[],
            json!({ "email": "bot@example.com", "company_website": "https://spam.example" })
                .to_string(),
        ),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        5,
        "honeypot must not call Buttondown"
    );

    // 6. Trusted proxy (127.0.0.1) honors X-Real-IP -> different real IPs get independent buckets
    let (st, _, _) = send(
        &app,
        post_json_from(
            "/api/addSubscriber",
            Ipv4Addr::LOCALHOST,
            &[("x-real-ip", "198.51.100.77")],
            json!({ "email": "proxied@example.com" }).to_string(),
        ),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    assert_eq!(calls.load(Ordering::SeqCst), 6);

    // 7. Validation errors (wrong honeypot type, bad email, overlong referrer)
    let (st, _, _) = send(
        &app,
        post_json_from(
            "/api/addSubscriber",
            Ipv4Addr::LOCALHOST,
            &[("x-real-ip", "198.51.100.78")],
            json!({ "email": "ok@example.com", "company_website": 123 }).to_string(),
        ),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    let (st, _, _) = send(
        &app,
        post_json_from(
            "/api/addSubscriber",
            Ipv4Addr::LOCALHOST,
            &[("x-real-ip", "198.51.100.79")],
            json!({ "email": "not-an-email" }).to_string(),
        ),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // 8. Upstream failure -> 502 Bad Gateway
    let (st, _, _) = send(
        &app,
        post_json_from(
            "/api/addSubscriber",
            Ipv4Addr::LOCALHOST,
            &[("x-real-ip", "198.51.100.80")],
            json!({ "email": "upstream-fail@example.com" }).to_string(),
        ),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_GATEWAY);
}

#[tokio::test]
async fn send_suggestion_guard_order_rate_limit_and_sqlite_persistence() {
    let (_tmp, app, pool, _state) = setup_m3_app(
        None,
        "https://api.buttondown.email/v1/subscribers".into(),
        "127.0.0.1/32",
    )
    .await;

    let peer = Ipv4Addr::new(198, 51, 100, 42);

    // Oversized body -> 413
    let huge = format!("{{\"title\":\"{}\",\"author\":\"A\"}}", "t".repeat(17_000));
    let (st, _, _) = send(&app, post_json_from("/api/sendSuggestion", peer, &[], huge)).await;
    assert_eq!(st, StatusCode::PAYLOAD_TOO_LARGE);

    // Invalid fields -> 400 (consumes 1 of 5 attempts)
    let (st, _, _) = send(
        &app,
        post_json_from(
            "/api/sendSuggestion",
            peer,
            &[],
            json!({ "title": "", "author": "Author" }).to_string(),
        ),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // 4 valid submissions -> 200 and stored in SQLite
    for i in 1..=4 {
        let (st, headers, _) = send(
            &app,
            post_json_from(
                "/api/sendSuggestion",
                peer,
                &[],
                json!({
                    "title": format!("Book {i}"),
                    "author": format!("Author {i}"),
                    "message": "Worth reading"
                })
                .to_string(),
            ),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
    }

    // 6th request within 1h -> 429
    let (st, _, _) = send(
        &app,
        post_json_from(
            "/api/sendSuggestion",
            peer,
            &[],
            json!({ "title": "Book 5", "author": "Author 5" }).to_string(),
        ),
    )
    .await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS);

    // Honeypot even AFTER 429 -> 200 fake success and 0 DB inserts
    let (st, _, _) = send(
        &app,
        post_json_from(
            "/api/sendSuggestion",
            peer,
            &[],
            json!({
                "title": "Spam Book",
                "author": "Bot",
                "company_website": "http://bot.invalid"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM book_suggestions")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 4);
}

#[tokio::test]
async fn admin_full_lifecycle_draft_preview_cover_upload_publish_csrf_and_2fa() {
    let (_tmp, app, pool, state) = setup_m3_app(
        None,
        "https://api.buttondown.email/v1/subscribers".into(),
        "127.0.0.1/32",
    )
    .await;

    // Seed a book suggestion so we can verify /admin/suggestions
    let (st, _, _) = send(
        &app,
        post_json_from(
            "/api/sendSuggestion",
            Ipv4Addr::new(198, 51, 100, 9),
            &[],
            json!({ "title": "The Timeless Way of Building", "author": "Christopher Alexander" })
                .to_string(),
        ),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // Provision admin account
    create_or_update_admin_user(&pool, "daniel", "correct-horse-battery")
        .await
        .unwrap();

    // 1. Unauthenticated /admin redirects to /admin/login with no-store
    let (st, headers, _) = send(
        &app,
        Request::builder()
            .uri("/admin")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::SEE_OTHER);
    assert_eq!(headers.get(header::LOCATION).unwrap(), "/admin/login");
    assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");

    // 2. Wrong password -> 401
    let (st, _, _) = send(
        &app,
        Request::builder()
            .method(Method::POST)
            .uri("/admin/login")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from("username=daniel&password=wrong-password"))
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // 3. Valid login -> 303 /admin with HttpOnly; SameSite=Lax; Secure cookie
    let (st, headers, _) = send(
        &app,
        Request::builder()
            .method(Method::POST)
            .uri("/admin/login")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from("username=daniel&password=correct-horse-battery"))
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::SEE_OTHER);
    assert_eq!(headers.get(header::LOCATION).unwrap(), "/admin");
    let raw_set_cookie = headers.get(header::SET_COOKIE).unwrap().to_str().unwrap();
    assert!(raw_set_cookie.contains("HttpOnly"));
    assert!(raw_set_cookie.contains("SameSite=Lax"));
    assert!(raw_set_cookie.contains("Secure"));
    let cookie = extract_cookie(&headers).expect("session cookie");

    // 4. Dashboard & Suggestions list
    let (st, _, body) = send(
        &app,
        Request::builder()
            .uri("/admin")
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let dash_html = String::from_utf8_lossy(&body);
    let csrf = extract_input_value(&dash_html, "csrf_token").expect("csrf token");

    let (st, _, body) = send(
        &app,
        Request::builder()
            .uri("/admin/suggestions")
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&body).contains("The Timeless Way of Building"));

    // 5. CSRF enforcement: POST without valid CSRF returns 403
    let (st, _, _) = send(
        &app,
        Request::builder()
            .method(Method::POST)
            .uri("/admin/posts/new")
            .header(header::COOKIE, &cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from("csrf_token=invalid&title=Test&status=draft"))
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // 6. Create draft post via admin
    let (st, headers, _) = send(
        &app,
        Request::builder()
            .method(Method::POST)
            .uri("/admin/posts/new")
            .header(header::COOKIE, &cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "csrf_token={csrf}&title=M3+Draft+Story&slug=m3-draft-story&description=Draft+desc&status=draft&body_text=Hello+from+M3+admin."
            )))
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::SEE_OTHER);
    let edit_path = headers
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(edit_path.starts_with("/admin/posts/"));

    // 7. Draft is 404 publicly (/blog/m3-draft-story and /og/blog/m3-draft-story)
    let (st, _, _) = send(
        &app,
        Request::builder()
            .uri("/blog/m3-draft-story")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (st, _, _) = send(
        &app,
        Request::builder()
            .uri("/og/blog/m3-draft-story")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // ...and 200 on authenticated /admin/preview/blog/m3-draft-story with noindex!
    let (st, headers, body) = send(
        &app,
        Request::builder()
            .uri("/admin/preview/blog/m3-draft-story")
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
    let preview_html = String::from_utf8_lossy(&body);
    assert!(preview_html.contains("M3 Draft Story"));
    assert!(preview_html.contains("noindex, nofollow"));

    // 8. Upload portrait EXIF+XMP+ICC JPEG cover -> upright 32x64, EXIF/XMP stripped, ICC kept
    let boundary = "----M3TestBoundary";
    let jpeg_bytes = build_portrait_exif_jpeg();
    let mut mp_body = Vec::new();
    mp_body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"csrf_token\"\r\n\r\n{csrf}\r\n"
        )
        .as_bytes(),
    );
    mp_body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"cover\"; filename=\"portrait.jpg\"\r\nContent-Type: image/jpeg\r\n\r\n"
        )
        .as_bytes(),
    );
    mp_body.extend_from_slice(&jpeg_bytes);
    mp_body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

    let (st, _, body) = send(
        &app,
        Request::builder()
            .method(Method::POST)
            .uri(format!("{edit_path}/cover"))
            .header(header::COOKIE, &cookie)
            .header(
                header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(Body::from(mp_body))
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let upload_html = String::from_utf8_lossy(&body);
    assert!(
        upload_html.contains("32×64"),
        "Portrait EXIF=6 must rotate to 32x64: {upload_html}"
    );

    // Verify stored media on /media/{sha256}
    let (cover_sha,): (String,) = sqlx::query_as(
        "SELECT m.sha256 FROM contents c JOIN media_assets m ON m.id = c.cover_media_id WHERE c.slug = 'm3-draft-story'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let (st, headers, stored_bytes) = send(
        &app,
        Request::builder()
            .uri(format!("/media/{cover_sha}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(headers.get(header::CONTENT_TYPE).unwrap(), "image/jpeg");
    let parsed_jpeg = Jpeg::from_bytes(Bytes::from(stored_bytes.clone())).unwrap();
    assert!(parsed_jpeg.exif().is_none(), "EXIF must be stripped");
    assert!(
        !stored_bytes
            .windows(b"PrivateCameraSerial-999".len())
            .any(|w| w == b"PrivateCameraSerial-999"),
        "XMP must be stripped"
    );
    assert_eq!(
        parsed_jpeg.icc_profile().expect("ICC kept").as_ref(),
        b"DISPLAY_P3_ICC_SAMPLE_PAYLOAD"
    );

    // 9. Corrupt upload rejected (400) and existing cover stays intact!
    let corrupt_bytes =
        std::fs::read(repo_root().join("baseline/fixtures/media/corrupt.png")).unwrap();
    let mut corrupt_mp = Vec::new();
    corrupt_mp.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"csrf_token\"\r\n\r\n{csrf}\r\n"
        )
        .as_bytes(),
    );
    corrupt_mp.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"cover\"; filename=\"corrupt.png\"\r\nContent-Type: image/png\r\n\r\n"
        )
        .as_bytes(),
    );
    corrupt_mp.extend_from_slice(&corrupt_bytes);
    corrupt_mp.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let (st, _, _) = send(
        &app,
        Request::builder()
            .method(Method::POST)
            .uri(format!("{edit_path}/cover"))
            .header(header::COOKIE, &cookie)
            .header(
                header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(Body::from(corrupt_mp))
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (cover_sha_after,): (String,) = sqlx::query_as(
        "SELECT m.sha256 FROM contents c JOIN media_assets m ON m.id = c.cover_media_id WHERE c.slug = 'm3-draft-story'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        cover_sha_after, cover_sha,
        "failed upload must not overwrite existing cover"
    );

    // 10. Publish post -> live on /, /blog/m3-draft-story, /rss.xml, /og/blog/m3-draft-story
    let (st, _, _) = send(
        &app,
        Request::builder()
            .method(Method::POST)
            .uri(&edit_path)
            .header(header::COOKIE, &cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "csrf_token={csrf}&title=M3+Published+Story&slug=m3-draft-story&description=Live+now&status=published&body_text=Published+body+content."
            )))
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    for (uri, needle) in [
        ("/", "M3 Published Story"),
        ("/blog", "M3 Published Story"),
        ("/blog/m3-draft-story", "Published body content."),
        ("/rss.xml", "M3 Published Story"),
    ] {
        let (st, _, body) = send(
            &app,
            Request::builder().uri(uri).body(Body::empty()).unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "expected 200 for {uri}");
        assert!(
            String::from_utf8_lossy(&body).contains(needle),
            "expected {needle} on {uri}"
        );
    }
    let (st, headers, _) = send(
        &app,
        Request::builder()
            .uri("/og/blog/m3-draft-story")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(headers.get(header::CONTENT_TYPE).unwrap(), "image/png");

    // 11. Enable TOTP 2FA on /admin/security
    let (st, _, body) = send(
        &app,
        Request::builder()
            .uri("/admin/security")
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let sec_html = String::from_utf8_lossy(&body);
    let secret_b32 = extract_input_value(&sec_html, "secret_base32").expect("secret_base32");
    let secret_bytes = Secret::Encoded(secret_b32.clone()).to_bytes().unwrap();
    let totp = TOTP::new(Algorithm::SHA1, 6, 1, 30, secret_bytes).unwrap();
    let live_code = totp.generate_current().unwrap();

    let (st, _, body) = send(
        &app,
        Request::builder()
            .method(Method::POST)
            .uri("/admin/security/2fa/enable")
            .header(header::COOKIE, &cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "csrf_token={csrf}&secret_base32={secret_b32}&code={live_code}"
            )))
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let enabled_html = String::from_utf8_lossy(&body);
    assert!(enabled_html.contains("One-Time Recovery Codes"));

    // Extract first recovery code from <li><code>XXXXX-XXXXX</code></li>
    let first_rc = enabled_html
        .split("<li><code>")
        .nth(1)
        .and_then(|s| s.split("</code></li>").next())
        .expect("first recovery code")
        .to_string();

    // Verify encrypted secret in DB is NOT plaintext Base32
    let (totp_enc,): (String,) =
        sqlx::query_as("SELECT totp_secret_enc FROM admin_users WHERE username = 'daniel'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(!totp_enc.contains(&secret_b32));

    // 12. Logout invalidates session
    let (st, _, _) = send(
        &app,
        Request::builder()
            .method(Method::POST)
            .uri("/admin/logout")
            .header(header::COOKIE, &cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!("csrf_token={csrf}")))
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::SEE_OTHER);
    let (st, headers, _) = send(
        &app,
        Request::builder()
            .uri("/admin")
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::SEE_OTHER);
    assert_eq!(headers.get(header::LOCATION).unwrap(), "/admin/login");

    // 13. Login again with 2FA enabled -> redirects to /admin/2fa; /admin blocked until 2FA passed
    let (st, headers, _) = send(
        &app,
        Request::builder()
            .method(Method::POST)
            .uri("/admin/login")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from("username=daniel&password=correct-horse-battery"))
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::SEE_OTHER);
    assert_eq!(headers.get(header::LOCATION).unwrap(), "/admin/2fa");
    let cookie2 = extract_cookie(&headers).unwrap();

    let (st, headers, _) = send(
        &app,
        Request::builder()
            .uri("/admin")
            .header(header::COOKIE, &cookie2)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::SEE_OTHER);
    assert_eq!(headers.get(header::LOCATION).unwrap(), "/admin/2fa");

    let (_, _, body_2fa) = send(
        &app,
        Request::builder()
            .uri("/admin/2fa")
            .header(header::COOKIE, &cookie2)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    let csrf2 = extract_input_value(&String::from_utf8_lossy(&body_2fa), "csrf_token").unwrap();

    // 14. Verify with one-time recovery code -> succeeds once
    let (st, headers, _) = send(
        &app,
        Request::builder()
            .method(Method::POST)
            .uri("/admin/2fa")
            .header(header::COOKIE, &cookie2)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!("csrf_token={csrf2}&code={first_rc}")))
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::SEE_OTHER);
    assert_eq!(headers.get(header::LOCATION).unwrap(), "/admin");

    // 15. Reusing the consumed recovery code on a fresh login MUST fail (401)
    let (_, headers, _) = send(
        &app,
        Request::builder()
            .method(Method::POST)
            .uri("/admin/login")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from("username=daniel&password=correct-horse-battery"))
            .unwrap(),
    )
    .await;
    let cookie3 = extract_cookie(&headers).unwrap();
    let (_, _, body_2fa3) = send(
        &app,
        Request::builder()
            .uri("/admin/2fa")
            .header(header::COOKIE, &cookie3)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    let csrf3 = extract_input_value(&String::from_utf8_lossy(&body_2fa3), "csrf_token").unwrap();
    let (st, _, _) = send(
        &app,
        Request::builder()
            .method(Method::POST)
            .uri("/admin/2fa")
            .header(header::COOKIE, &cookie3)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!("csrf_token={csrf3}&code={first_rc}")))
            .unwrap(),
    )
    .await;
    assert_eq!(
        st,
        StatusCode::UNAUTHORIZED,
        "recovery code must be single-use"
    );

    // 16. Expired session is rejected and redirects to /admin/login
    sqlx::query("UPDATE admin_sessions SET expires_at = '2020-01-01T00:00:00Z'")
        .execute(&pool)
        .await
        .unwrap();
    let (st, headers, _) = send(
        &app,
        Request::builder()
            .uri("/admin")
            .header(header::COOKIE, &cookie2)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::SEE_OTHER);
    assert_eq!(headers.get(header::LOCATION).unwrap(), "/admin/login");
    assert_eq!(state.media_pipeline.max_concurrent(), 2);
}

#[tokio::test]
async fn editing_imported_m1_rich_post_title_preserves_all_structured_blocks_and_html() {
    let (_tmp, app, pool, _state) = setup_m3_app(
        None,
        "https://api.buttondown.email/v1/subscribers".into(),
        "127.0.0.1/32",
    )
    .await;

    // 1. Snapshot imported M1 fixture `designing-calm-systems` BEFORE editing
    let (post_id, blocks_before, html_before): (String, String, String) = sqlx::query_as(
        "SELECT id, body_blocks_json, body_html FROM contents WHERE slug = 'designing-calm-systems'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let parsed_before: Vec<Value> = serde_json::from_str(&blocks_before).unwrap();
    assert_eq!(parsed_before.len(), 10, "fixture has 10 structured blocks");

    // 2. Authenticate as admin
    create_or_update_admin_user(&pool, "editor", "editor-password-123")
        .await
        .unwrap();
    let (_, headers, _) = send(
        &app,
        Request::builder()
            .method(Method::POST)
            .uri("/admin/login")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from("username=editor&password=editor-password-123"))
            .unwrap(),
    )
    .await;
    let cookie = extract_cookie(&headers).expect("cookie");

    // 3. Open edit form and confirm structured body preservation notice (no lossy textarea)
    let (st, _, form_bytes) = send(
        &app,
        Request::builder()
            .uri(format!("/admin/posts/{post_id}"))
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let form_html = String::from_utf8_lossy(&form_bytes);
    assert!(form_html.contains("Structured body preserved"));
    assert!(form_html.contains("10 blocks"));
    let csrf = extract_input_value(&form_html, "csrf_token").expect("csrf");

    // 4. Update ONLY title (and even verify a forged body_mode=plain cannot destroy structured body)
    let (st, _, _) = send(
        &app,
        Request::builder()
            .method(Method::POST)
            .uri(format!("/admin/posts/{post_id}"))
            .header(header::COOKIE, &cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "csrf_token={csrf}&title=Designing+Calm+Systems+Revised&slug=designing-calm-systems&description=Updated+desc&status=published&body_mode=preserve"
            )))
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // 5. Verify DB body_blocks_json and body_html are byte-exact identical
    let (title_after, blocks_after, html_after): (String, String, String) =
        sqlx::query_as("SELECT title, body_blocks_json, body_html FROM contents WHERE id = ?")
            .bind(&post_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(title_after, "Designing Calm Systems Revised");
    assert_eq!(
        blocks_after, blocks_before,
        "all 10 structured blocks must be preserved verbatim"
    );
    assert_eq!(
        html_after, html_before,
        "rendered HTML (images, tables, videos, links, code blocks, heading UUIDs) must be preserved verbatim"
    );

    // 6. Verify rendered public page contains updated title + preserved anchors, image, table, video, code, links
    let (st, _, page_bytes) = send(
        &app,
        Request::builder()
            .uri("/blog/designing-calm-systems")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let page_html = String::from_utf8_lossy(&page_bytes);
    assert!(page_html.contains("Designing Calm Systems Revised"));
    assert!(page_html.contains("id=\"10000000000040008000000000000102\""));
    assert!(page_html.contains("notion-image-figure"));
    assert!(page_html.contains("notion-simple-table"));
    assert!(page_html.contains("youtube-nocookie.com/embed/"));
    assert!(page_html.contains("codeblock-code"));
    assert!(page_html.contains("href=\"/about\""));
    assert!(page_html.contains(
        "https://example.com/documentation/architecture/very-long-unbroken-segment-to-verify-overflow-wrap-anywhere-on-narrow-mobile-viewports"
    ));

    // 7. Even a forged body_mode=plain&body_text=wipe must NOT overwrite structured blocks
    let (st, _, _) = send(
        &app,
        Request::builder()
            .method(Method::POST)
            .uri(format!("/admin/posts/{post_id}"))
            .header(header::COOKIE, &cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "csrf_token={csrf}&title=Designing+Calm+Systems+Revised&slug=designing-calm-systems&description=Updated+desc&status=published&body_mode=plain&body_text=wipe+everything"
            )))
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (blocks_after_forged, html_after_forged): (String, String) =
        sqlx::query_as("SELECT body_blocks_json, body_html FROM contents WHERE id = ?")
            .bind(&post_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(blocks_after_forged, blocks_before);
    assert_eq!(html_after_forged, html_before);
}

#[tokio::test]
async fn concurrent_recovery_code_use_allows_only_one_and_db_error_returns_500() {
    let (_tmp, app, pool, _state) = setup_m3_app(
        None,
        "https://api.buttondown.email/v1/subscribers".into(),
        "127.0.0.1/32",
    )
    .await;

    create_or_update_admin_user(&pool, "raceadmin", "race-password-123")
        .await
        .unwrap();

    // Login & enable TOTP 2FA to get 8 recovery codes
    let (_, headers, _) = send(
        &app,
        Request::builder()
            .method(Method::POST)
            .uri("/admin/login")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from("username=raceadmin&password=race-password-123"))
            .unwrap(),
    )
    .await;
    let init_cookie = extract_cookie(&headers).unwrap();
    let (_, _, sec_body) = send(
        &app,
        Request::builder()
            .uri("/admin/security")
            .header(header::COOKIE, &init_cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    let sec_html = String::from_utf8_lossy(&sec_body);
    let csrf = extract_input_value(&sec_html, "csrf_token").unwrap();
    let secret_b32 = extract_input_value(&sec_html, "secret_base32").unwrap();
    let secret_bytes = Secret::Encoded(secret_b32.clone()).to_bytes().unwrap();
    let totp = TOTP::new(Algorithm::SHA1, 6, 1, 30, secret_bytes).unwrap();
    let live_code = totp.generate_current().unwrap();

    let (st, _, enabled_body) = send(
        &app,
        Request::builder()
            .method(Method::POST)
            .uri("/admin/security/2fa/enable")
            .header(header::COOKIE, &init_cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "csrf_token={csrf}&secret_base32={secret_b32}&code={live_code}"
            )))
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let enabled_html = String::from_utf8_lossy(&enabled_body);
    let codes: Vec<String> = enabled_html
        .split("<li><code>")
        .skip(1)
        .filter_map(|s| s.split("</code></li>").next().map(ToOwned::to_owned))
        .collect();
    assert_eq!(codes.len(), 8);
    let shared_rc = codes[0].clone();
    let second_rc = codes[1].clone();

    // Open TWO concurrent MFA-pending sessions
    let (_, h_a, _) = send(
        &app,
        Request::builder()
            .method(Method::POST)
            .uri("/admin/login")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from("username=raceadmin&password=race-password-123"))
            .unwrap(),
    )
    .await;
    let (_, h_b, _) = send(
        &app,
        Request::builder()
            .method(Method::POST)
            .uri("/admin/login")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from("username=raceadmin&password=race-password-123"))
            .unwrap(),
    )
    .await;
    let cookie_a = extract_cookie(&h_a).unwrap();
    let cookie_b = extract_cookie(&h_b).unwrap();

    let (_, _, page_a) = send(
        &app,
        Request::builder()
            .uri("/admin/2fa")
            .header(header::COOKIE, &cookie_a)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    let (_, _, page_b) = send(
        &app,
        Request::builder()
            .uri("/admin/2fa")
            .header(header::COOKIE, &cookie_b)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    let csrf_a = extract_input_value(&String::from_utf8_lossy(&page_a), "csrf_token").unwrap();
    let csrf_b = extract_input_value(&String::from_utf8_lossy(&page_b), "csrf_token").unwrap();

    // Fire BOTH requests concurrently with the SAME recovery code
    let req_a = Request::builder()
        .method(Method::POST)
        .uri("/admin/2fa")
        .header(header::COOKIE, &cookie_a)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(format!("csrf_token={csrf_a}&code={shared_rc}")))
        .unwrap();
    let req_b = Request::builder()
        .method(Method::POST)
        .uri("/admin/2fa")
        .header(header::COOKIE, &cookie_b)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(format!("csrf_token={csrf_b}&code={shared_rc}")))
        .unwrap();

    let ((st_a, _, _), (st_b, _, _)) = tokio::join!(send(&app, req_a), send(&app, req_b));
    let successes = [st_a, st_b]
        .iter()
        .filter(|&&s| s == StatusCode::SEE_OTHER)
        .count();
    let failures = [st_a, st_b]
        .iter()
        .filter(|&&s| s == StatusCode::UNAUTHORIZED)
        .count();
    assert_eq!(
        (successes, failures),
        (1, 1),
        "exactly one concurrent request may consume a recovery code (got {st_a}, {st_b})"
    );

    let (remaining_json,): (String,) =
        sqlx::query_as("SELECT recovery_codes_json FROM admin_users WHERE username = 'raceadmin'")
            .fetch_one(&pool)
            .await
            .unwrap();
    let remaining: Vec<String> = serde_json::from_str(&remaining_json).unwrap();
    assert_eq!(remaining.len(), 7);

    // Inject DB write failure on admin_sessions upgrade -> must return 500 AND rollback recovery code!
    sqlx::query(
        "CREATE TRIGGER fail_session_mfa BEFORE UPDATE ON admin_sessions \
         BEGIN SELECT RAISE(ABORT, 'simulated db write failure'); END;",
    )
    .execute(&pool)
    .await
    .unwrap();

    let (_, h_c, _) = send(
        &app,
        Request::builder()
            .method(Method::POST)
            .uri("/admin/login")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from("username=raceadmin&password=race-password-123"))
            .unwrap(),
    )
    .await;
    let cookie_c = extract_cookie(&h_c).unwrap();
    let (_, _, page_c) = send(
        &app,
        Request::builder()
            .uri("/admin/2fa")
            .header(header::COOKIE, &cookie_c)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    let csrf_c = extract_input_value(&String::from_utf8_lossy(&page_c), "csrf_token").unwrap();

    let (st_err, _, _) = send(
        &app,
        Request::builder()
            .method(Method::POST)
            .uri("/admin/2fa")
            .header(header::COOKIE, &cookie_c)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!("csrf_token={csrf_c}&code={second_rc}")))
            .unwrap(),
    )
    .await;
    assert_eq!(
        st_err,
        StatusCode::INTERNAL_SERVER_ERROR,
        "DB error during MFA upgrade must surface as 500"
    );

    // Confirm transaction rolled back so second_rc was NOT lost
    let (after_err_json,): (String,) =
        sqlx::query_as("SELECT recovery_codes_json FROM admin_users WHERE username = 'raceadmin'")
            .fetch_one(&pool)
            .await
            .unwrap();
    let after_err: Vec<String> = serde_json::from_str(&after_err_json).unwrap();
    assert_eq!(
        after_err.len(),
        7,
        "rolled-back transaction must preserve unused recovery code"
    );
}

#[tokio::test]
async fn add_subscriber_rejects_upstream_302_redirect_and_timeout() {
    let mock_router = Router::new().route(
        "/v1/subscribers",
        post(|body: String| async move {
            if body.contains("redirect@example.com") {
                return (
                    StatusCode::FOUND,
                    [(header::LOCATION, "https://buttondown.email/login")],
                    "redirect",
                );
            }
            if body.contains("timeout@example.com") {
                tokio::time::sleep(std::time::Duration::from_secs(6)).await;
                return (
                    StatusCode::CREATED,
                    [(header::LOCATION, "")],
                    "{\"id\":\"too-late\"}",
                );
            }
            (
                StatusCode::CREATED,
                [(header::LOCATION, "")],
                "{\"id\":\"ok\"}",
            )
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, mock_router).await;
    });

    let (_tmp, app, _pool, _state) = setup_m3_app(
        Some("test-bd-key".into()),
        format!("http://{addr}/v1/subscribers"),
        "127.0.0.1/32",
    )
    .await;

    // 1. Upstream 302 redirect must NOT report 201 success -> 502 with generic error message
    let (st, headers, body) = send(
        &app,
        post_json_from(
            "/api/addSubscriber",
            Ipv4Addr::new(198, 51, 100, 91),
            &[],
            json!({ "email": "redirect@example.com" }).to_string(),
        ),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_GATEWAY);
    assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
    let parsed: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        parsed["error"],
        "Something went wrong. Please try again later."
    );

    // 2. Upstream timeout (>5s) must return 504 with generic error message
    let (st, headers, body) = send(
        &app,
        post_json_from(
            "/api/addSubscriber",
            Ipv4Addr::new(198, 51, 100, 92),
            &[],
            json!({ "email": "timeout@example.com" }).to_string(),
        ),
    )
    .await;
    assert_eq!(st, StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
    let parsed: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        parsed["error"],
        "Something went wrong. Please try again later."
    );
}

#[tokio::test]
async fn admin_cover_upload_upright_webp_strips_xmp_keeps_icc_and_rejects_broken() {
    use image::codecs::webp::WebPEncoder;
    use img_parts::riff::{RiffChunk, RiffContent};
    use img_parts::webp::WebP;

    let (_tmp, app, pool, _state) = setup_m3_app(
        None,
        "https://api.buttondown.email/v1/subscribers".into(),
        "127.0.0.1/32",
    )
    .await;

    create_or_update_admin_user(&pool, "webpadmin", "webp-password-123")
        .await
        .unwrap();
    let (_, headers, _) = send(
        &app,
        Request::builder()
            .method(Method::POST)
            .uri("/admin/login")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from("username=webpadmin&password=webp-password-123"))
            .unwrap(),
    )
    .await;
    let cookie = extract_cookie(&headers).unwrap();

    let (post_id,): (String,) =
        sqlx::query_as("SELECT id FROM contents WHERE slug = 'designing-calm-systems'")
            .fetch_one(&pool)
            .await
            .unwrap();
    let (_, _, form_body) = send(
        &app,
        Request::builder()
            .uri(format!("/admin/posts/{post_id}"))
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    let csrf = extract_input_value(&String::from_utf8_lossy(&form_body), "csrf_token").unwrap();

    // Build upright WebP with XMP chunk + VP8X XMP bit + ICCP profile
    let img = RgbImage::from_pixel(40, 24, image::Rgb([90, 160, 110]));
    let mut raw_webp = Vec::new();
    WebPEncoder::new_lossless(&mut raw_webp)
        .encode(img.as_raw(), 40, 24, ColorType::Rgb8.into())
        .unwrap();
    let mut webp = WebP::from_bytes(Bytes::from(raw_webp)).unwrap();
    webp.set_icc_profile(Some(Bytes::from_static(b"WEBP_ICC_KEEP_ME_123")));
    webp.chunks_mut().push(RiffChunk::new(
        *b"XMP ",
        RiffContent::Data(Bytes::from_static(b"<x:xmpmeta>WebpPrivateGPS</x:xmpmeta>")),
    ));
    if let Some(vp8x) = webp.chunks_mut().iter_mut().find(|c| c.id() == *b"VP8X")
        && let RiffContent::Data(data) = vp8x.content_mut()
    {
        let mut patched = data.to_vec();
        patched[0] |= 0x04;
        *data = Bytes::from(patched);
    }
    let mut upload_bytes = Vec::new();
    webp.encoder().write_to(&mut upload_bytes).unwrap();

    let boundary = "----WebpTestBoundary";
    let mut mp = Vec::new();
    mp.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"csrf_token\"\r\n\r\n{csrf}\r\n"
        )
        .as_bytes(),
    );
    mp.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"cover\"; filename=\"sample.webp\"\r\nContent-Type: image/webp\r\n\r\n"
        )
        .as_bytes(),
    );
    mp.extend_from_slice(&upload_bytes);
    mp.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

    let (st, _, _) = send(
        &app,
        Request::builder()
            .method(Method::POST)
            .uri(format!("/admin/posts/{post_id}/cover"))
            .header(header::COOKIE, &cookie)
            .header(
                header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(Body::from(mp))
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (sha,): (String,) = sqlx::query_as(
        "SELECT m.sha256 FROM contents c JOIN media_assets m ON m.id = c.cover_media_id WHERE c.id = ?",
    )
    .bind(&post_id)
    .fetch_one(&pool)
    .await
    .unwrap();

    let (st, headers, served) = send(
        &app,
        Request::builder()
            .uri(format!("/media/{sha}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(headers.get(header::CONTENT_TYPE).unwrap(), "image/webp");
    assert!(
        !served
            .windows(b"WebpPrivateGPS".len())
            .any(|w| w == b"WebpPrivateGPS"),
        "XMP must be absent from served WebP"
    );
    let parsed = WebP::from_bytes(Bytes::from(served.clone())).unwrap();
    assert!(!parsed.has_chunk(*b"XMP "));
    assert_eq!(
        parsed.icc_profile().expect("ICC preserved").as_ref(),
        b"WEBP_ICC_KEEP_ME_123"
    );
    let dec = image::load_from_memory_with_format(&served, image::ImageFormat::WebP).unwrap();
    assert_eq!((dec.width(), dec.height()), (40, 24));
}

#[tokio::test]
async fn admin_edit_preserves_submitted_draft_on_error_and_detects_concurrent_tab_conflict() {
    let (_tmp, app, pool, _state) =
        setup_m3_app(None, "http://127.0.0.1:9".into(), "127.0.0.1/32").await;
    create_or_update_admin_user(&pool, "editor", "strong-pass-123")
        .await
        .unwrap();

    // Seed two plain posts
    for (id, slug, title, modified_at) in [
        (
            "post-a",
            "existing-slug-a",
            "Original A",
            "2026-05-01T10:00:00Z",
        ),
        (
            "post-b",
            "existing-slug-b",
            "Original B",
            "2026-05-01T10:00:00Z",
        ),
    ] {
        sqlx::query(
            r#"
            INSERT INTO contents (
                id, kind, slug, title, description, status, published_at, modified_at,
                is_featured, show_navigation, body_blocks_json, body_html
            ) VALUES (
                ?, 'post', ?, ?, 'desc', 'draft', NULL, ?,
                0, 0, '[{"type":"paragraph","text":"Initial body"}]', '<p>Initial body</p>'
            )
            "#,
        )
        .bind(id)
        .bind(slug)
        .bind(title)
        .bind(modified_at)
        .execute(&pool)
        .await
        .unwrap();
    }

    // Log in
    let (st, headers, _) = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/admin/login")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from("username=editor&password=strong-pass-123"))
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::SEE_OTHER);
    let cookie = extract_cookie(&headers).unwrap();

    // Open post-a in two tabs (both capture the same CSRF token and expected_modified_at)
    let (st, _, edit_html) = send(
        &app,
        Request::builder()
            .uri("/admin/posts/post-a")
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let edit_html_str = String::from_utf8(edit_html).unwrap();
    let csrf = extract_input_value(&edit_html_str, "csrf_token").unwrap();
    let expected_mod = extract_input_value(&edit_html_str, "expected_modified_at").unwrap();
    assert_eq!(expected_mod, "2026-05-01T10:00:00Z");

    // 1. Duplicate slug error MUST return 409 AND keep the newly typed title & body in the form
    let (st, _, conflict_body) = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/admin/posts/post-a")
            .header(header::COOKIE, &cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "csrf_token={csrf}&expected_modified_at={expected_mod}&title=Unsaved+Draft+Title&slug=existing-slug-b&description=New+desc&status=draft&body_mode=plain&body_text=Important+paragraph+not+lost"
            )))
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT);
    let conflict_html = String::from_utf8(conflict_body).unwrap();
    assert!(conflict_html.contains("Unsaved Draft Title"));
    assert!(conflict_html.contains("Important paragraph not lost"));

    // 2. Tab 1 saves cleanly with the original expected_modified_at
    let (st, _, _) = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/admin/posts/post-a")
            .header(header::COOKIE, &cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "csrf_token={csrf}&expected_modified_at={expected_mod}&title=Tab+1+Saved&slug=existing-slug-a&description=Tab+1&status=draft&body_mode=plain&body_text=Tab+1+content"
            )))
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // 3. Tab 2 tries to save with the stale expected_modified_at -> MUST return 409, NOT overwrite Tab 1, and keep Tab 2's text
    let (st, _, stale_body) = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/admin/posts/post-a")
            .header(header::COOKIE, &cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "csrf_token={csrf}&expected_modified_at={expected_mod}&title=Tab+2+Attempt&slug=existing-slug-a&description=Tab+2&status=draft&body_mode=plain&body_text=Tab+2+draft+kept"
            )))
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT);
    let stale_html = String::from_utf8(stale_body).unwrap();
    assert!(stale_html.contains("modified in another tab"));
    assert!(stale_html.contains("Tab 2 Attempt"));
    assert!(stale_html.contains("Tab 2 draft kept"));

    // Confirm DB still holds Tab 1's saved title
    let saved_title: (String,) = sqlx::query_as("SELECT title FROM contents WHERE id = 'post-a'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(saved_title.0, "Tab 1 Saved");
}
