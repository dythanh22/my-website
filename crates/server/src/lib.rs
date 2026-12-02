pub mod admin;
pub mod backup;
pub mod catalogs;
pub mod config;
pub mod content;
pub mod db;
pub mod feeds;
pub mod importer;
pub mod media_pipeline;
pub mod og;
pub mod profile;
pub mod proxies;
pub mod public_api;
pub mod rate_limit;
pub mod revalidate;
pub mod routes;
pub mod security;

use anyhow::Context;
use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::middleware;
use axum::routing::{get, post};
use sqlx::SqlitePool;
use std::fs;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tera::Tera;
use tower_http::compression::CompressionLayer;
use tower_http::services::{ServeDir, ServeFile};
use tower_http::timeout::TimeoutLayer;
use tower_http::trace::TraceLayer;

use crate::admin::{
    admin_2fa_get, admin_2fa_post, admin_dashboard_get, admin_login_get, admin_login_post,
    admin_logout_post, admin_post_cover_upload, admin_post_edit_get, admin_post_edit_post,
    admin_post_new_get, admin_post_new_post, admin_preview_blog_get,
    admin_security_disable_2fa_post, admin_security_enable_2fa_post, admin_security_get,
    admin_suggestions_get,
};
use crate::config::AppConfig;
use crate::feeds::{robots_handler, rss_handler, sitemap_handler};
use crate::media_pipeline::{MAX_UPLOAD_BYTES, MediaPipeline};
use crate::og::OgRenderer;
use crate::profile::SiteProfile;
use crate::proxies::{book_cover_handler, tool_icon_handler};
use crate::public_api::{add_subscriber_handler, send_suggestion_handler};
use crate::rate_limit::RateLimiter;
use crate::revalidate::revalidate_handler;
use crate::routes::{
    ExperienceFile, InterestsFile, about_handler, blog_index_handler, blog_post_handler,
    bookmarks_handler, books_handler, home_handler, media_handler, newsletter_handler,
    not_found_handler, photos_handler, standalone_page_handler, tools_handler, webmanifest_handler,
};
use crate::security::security_headers_middleware;

pub type ToolIconRefresher =
    Arc<dyn Fn(&str, &str) -> Pin<Box<dyn Future<Output = Option<String>> + Send>> + Send + Sync>;

pub struct AppState {
    pub config: AppConfig,
    pub pool: SqlitePool,
    pub tera: Tera,
    pub profile: SiteProfile,
    pub experience: ExperienceFile,
    pub interests: InterestsFile,
    pub og_renderer: Arc<OgRenderer>,
    pub http_client: reqwest::Client,
    pub rate_limiter: RateLimiter,
    pub media_pipeline: MediaPipeline,
    pub last_good_rss: RwLock<Option<String>>,
    pub tool_icon_refresher: Option<ToolIconRefresher>,
}

impl AppState {
    pub fn new(config: AppConfig, pool: SqlitePool) -> anyhow::Result<Self> {
        let glob = format!("{}/**/*.html", config.templates_dir.display());
        let tera = Tera::new(&glob)
            .with_context(|| format!("Failed to load Tera templates from {glob}"))?;

        let profile_path = std::env::var("SITE_PROFILE_PATH")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| config.data_dir.join("site.json"));
        let mut profile = SiteProfile::load(&profile_path)?;
        if profile.features.newsletter && config.buttondown_api_key.is_none() {
            tracing::info!("Newsletter disabled until BUTTONDOWN_API_KEY is configured");
            profile.features.newsletter = false;
        }

        let exp_path = config.data_dir.join("experience.json");
        let experience: ExperienceFile = serde_json::from_str(
            &fs::read_to_string(&exp_path)
                .with_context(|| format!("Failed reading {}", exp_path.display()))?,
        )
        .context("Invalid experience.json")?;

        let int_path = config.data_dir.join("interests.json");
        let interests: InterestsFile = serde_json::from_str(
            &fs::read_to_string(&int_path)
                .with_context(|| format!("Failed reading {}", int_path.display()))?,
        )
        .context("Invalid interests.json")?;

        let og_renderer = Arc::new(OgRenderer::load(&config.assets_dir)?);
        let http_client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("Failed creating HTTP client")?;
        let media_pipeline = MediaPipeline::new(config.media_max_concurrent);

        Ok(Self {
            config,
            pool,
            tera,
            profile,
            experience,
            interests,
            og_renderer,
            http_client,
            rate_limiter: RateLimiter::new(),
            media_pipeline,
            last_good_rss: RwLock::new(None),
            tool_icon_refresher: None,
        })
    }
}

fn resolve_static_file(
    override_dir: Option<&std::path::Path>,
    static_dir: &std::path::Path,
    rel_path: &str,
) -> std::path::PathBuf {
    if let Some(dir) = override_dir {
        let candidate = dir.join(rel_path);
        if candidate.is_file() {
            return candidate;
        }
    }
    static_dir.join(rel_path)
}

pub fn build_router(state: Arc<AppState>) -> Router {
    let static_dir = state.config.static_dir.clone();
    let static_override_dir = state.config.static_override_dir.clone();
    let static_router = if let Some(ref override_dir) = static_override_dir {
        Router::new()
            .route("/favicons/site.webmanifest", get(webmanifest_handler))
            .fallback_service(ServeDir::new(override_dir).fallback(ServeDir::new(&static_dir)))
    } else {
        Router::new()
            .route("/favicons/site.webmanifest", get(webmanifest_handler))
            .fallback_service(ServeDir::new(&static_dir))
    };
    let lightswitch_file = resolve_static_file(
        static_override_dir.as_deref(),
        &static_dir,
        "lightswitch.mp3",
    );
    let avatar_file = resolve_static_file(
        static_override_dir.as_deref(),
        &static_dir,
        "avatar-small.jpg",
    );
    let favicon_file = resolve_static_file(
        static_override_dir.as_deref(),
        &static_dir,
        "favicons/favicon.ico",
    );

    Router::new()
        // Static routes always take precedence over dynamic /{slug}
        .route("/", get(home_handler))
        .route("/about", get(about_handler))
        .route("/blog", get(blog_index_handler))
        .route("/blog/{slug}", get(blog_post_handler))
        .route("/books", get(books_handler))
        .route("/tools", get(tools_handler))
        .route("/bookmarks", get(bookmarks_handler))
        .route("/photos", get(photos_handler))
        .route("/newsletter", get(newsletter_handler))
        .route("/rss.xml", get(rss_handler))
        .route("/sitemap.xml", get(sitemap_handler))
        .route("/robots.txt", get(robots_handler))
        .route("/site.webmanifest", get(webmanifest_handler))
        .route("/og/blog/{slug}", get(og_blog_handler_wrap))
        .route("/api/book-cover", get(book_cover_handler))
        .route("/api/tool-icon", get(tool_icon_handler))
        .route("/api/revalidate", post(revalidate_handler))
        .route("/api/addSubscriber", post(add_subscriber_handler))
        .route("/api/sendSuggestion", post(send_suggestion_handler))
        // Web Admin (Argon2id + sessions + CSRF + optional TOTP 2FA)
        .route("/admin", get(admin_dashboard_get))
        .route("/admin/login", get(admin_login_get).post(admin_login_post))
        .route("/admin/2fa", get(admin_2fa_get).post(admin_2fa_post))
        .route("/admin/logout", post(admin_logout_post))
        .route(
            "/admin/posts/new",
            get(admin_post_new_get).post(admin_post_new_post),
        )
        .route(
            "/admin/posts/{id}",
            get(admin_post_edit_get).post(admin_post_edit_post),
        )
        .route(
            "/admin/posts/{id}/cover",
            post(admin_post_cover_upload).layer(DefaultBodyLimit::max(MAX_UPLOAD_BYTES + 262_144)),
        )
        .route("/admin/preview/blog/{slug}", get(admin_preview_blog_get))
        .route(
            "/admin/pages/new",
            get(admin_post_new_get).post(admin_post_new_post),
        )
        .route(
            "/admin/pages/{id}/preview",
            get(admin::collections::page_preview),
        )
        .route(
            "/admin/pages/{id}/delete",
            post(admin::collections::page_delete),
        )
        .route(
            "/admin/collections/{section}",
            get(admin::collections::list),
        )
        .route(
            "/admin/collections/{section}/{id}",
            get(admin::collections::edit)
                .post(admin::collections::save)
                .layer(DefaultBodyLimit::max(MAX_UPLOAD_BYTES + 262_144)),
        )
        .route("/admin/suggestions", get(admin_suggestions_get))
        .route("/admin/security", get(admin_security_get))
        .route(
            "/admin/security/2fa/enable",
            post(admin_security_enable_2fa_post),
        )
        .route(
            "/admin/security/2fa/disable",
            post(admin_security_disable_2fa_post),
        )
        .route("/media/{sha256}", get(media_handler))
        .nest("/static", static_router)
        .route_service("/lightswitch.mp3", ServeFile::new(lightswitch_file))
        .route_service("/avatar-small.jpg", ServeFile::new(avatar_file))
        .route_service("/favicon.ico", ServeFile::new(favicon_file))
        // Dynamic standalone pages (/{slug}, e.g. /privacy)
        .route("/{slug}", get(standalone_page_handler))
        .fallback(not_found_handler)
        .layer(middleware::from_fn(security_headers_middleware))
        .layer(CompressionLayer::new())
        .layer(TimeoutLayer::with_status_code(
            axum::http::StatusCode::REQUEST_TIMEOUT,
            Duration::from_secs(30),
        ))
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

async fn og_blog_handler_wrap(
    state: axum::extract::State<Arc<AppState>>,
    slug: axum::extract::Path<String>,
) -> axum::response::Response {
    crate::og::og_blog_handler(state, slug).await
}
