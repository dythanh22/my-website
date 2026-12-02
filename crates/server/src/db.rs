use anyhow::Context;
use serde::Serialize;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{FromRow, SqlitePool};
use std::str::FromStr;
use std::time::Duration;

#[derive(Debug, Clone, FromRow, Serialize)]
pub struct ContentRow {
    pub id: String,
    pub kind: String,
    pub slug: String,
    pub title: String,
    pub description: Option<String>,
    pub status: String,
    pub published_at: Option<String>,
    pub modified_at: Option<String>,
    pub is_featured: bool,
    pub show_navigation: bool,
    pub cover_media_sha256: Option<String>,
    pub cover_media_width: Option<i64>,
    pub cover_media_height: Option<i64>,
    pub cover_video_url: Option<String>,
    pub cover_icon: Option<String>,
    pub social_media_sha256: Option<String>,
    pub source_id: Option<String>,
    pub body_blocks_json: String,
    pub body_html: String,
}

#[derive(Debug, Clone, FromRow, Serialize)]
pub struct PostSummaryRow {
    pub id: String,
    pub slug: String,
    pub title: String,
    pub description: Option<String>,
    pub status: String,
    pub published_at: Option<String>,
    pub modified_at: Option<String>,
}

#[derive(Debug, Clone, FromRow, Serialize)]
pub struct SitemapEntry {
    pub slug: String,
    pub status: String,
    pub published_at: Option<String>,
    pub modified_at: Option<String>,
}

#[derive(Debug, Clone, FromRow, Serialize)]
pub struct MediaAssetRow {
    pub id: String,
    pub sha256: String,
    pub storage_path: String,
    pub mime_type: String,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub dominant_tint: Option<String>,
    pub alt_default: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, FromRow, Serialize)]
pub struct BookRow {
    pub id: String,
    pub title: String,
    pub author: String,
    pub rating: Option<i64>,
    pub is_favorite: bool,
    pub is_read: bool,
    pub date_read: Option<String>,
    pub cover_media_sha256: Option<String>,
    pub external_cover_url: Option<String>,
    pub source_id: Option<String>,
}

#[derive(Debug, Clone, FromRow, Serialize)]
pub struct ToolRow {
    pub id: String,
    pub public_record_id: String,
    pub public_file_id: String,
    pub name: String,
    pub description: String,
    pub platform: String,
    pub link: String,
    pub is_affiliate: bool,
    pub sort_key: i64,
    pub icon_media_sha256: Option<String>,
    pub external_icon_url: Option<String>,
    pub icon_tint: Option<String>,
    pub source_id: Option<String>,
}

#[derive(Debug, Clone, FromRow, Serialize)]
pub struct BookmarkRow {
    pub id: String,
    pub title: String,
    pub excerpt: String,
    pub link: String,
    pub bookmark_type: String,
    pub cover_media_sha256: Option<String>,
    pub cover_url: Option<String>,
    pub created_at: String,
    pub is_important: bool,
    pub source_id: Option<String>,
}

#[derive(Debug, Clone, FromRow, Serialize)]
pub struct PhotoRow {
    pub id: String,
    pub trip_name: String,
    pub media_sha256: Option<String>,
    pub external_url: Option<String>,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub caption: Option<String>,
    pub taken_at: Option<String>,
    pub source_id: Option<String>,
}

pub async fn connect_and_migrate(database_url: &str) -> anyhow::Result<SqlitePool> {
    let options = SqliteConnectOptions::from_str(database_url)
        .with_context(|| format!("Invalid DATABASE_URL: {database_url}"))?
        .create_if_missing(true)
        .foreign_keys(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        .busy_timeout(Duration::from_millis(5000));

    let pool = SqlitePoolOptions::new()
        .max_connections(8)
        .connect_with(options)
        .await
        .with_context(|| format!("Failed to connect SQLite at {database_url}"))?;

    sqlx::migrate!("../../migrations")
        .run(&pool)
        .await
        .context("Failed to run SQLite migrations")?;

    Ok(pool)
}

/// Connects to an already-existing SQLite database without creating it or running migrations.
pub async fn connect_existing_no_migrate(
    database_url: &str,
    read_only: bool,
) -> anyhow::Result<SqlitePool> {
    let options = SqliteConnectOptions::from_str(database_url)
        .with_context(|| format!("Invalid DATABASE_URL: {database_url}"))?
        .create_if_missing(false)
        .read_only(read_only)
        .foreign_keys(true)
        .busy_timeout(Duration::from_millis(5000));

    let pool = SqlitePoolOptions::new()
        .max_connections(2)
        .connect_with(options)
        .await
        .with_context(|| format!("Failed to open existing SQLite DB at {database_url}"))?;

    Ok(pool)
}

const CONTENT_SELECT: &str = r#"
    SELECT
        c.id,
        c.kind,
        c.slug,
        c.title,
        c.description,
        c.status,
        c.published_at,
        c.modified_at,
        c.is_featured,
        c.show_navigation,
        cm.sha256 AS cover_media_sha256,
        cm.width AS cover_media_width,
        cm.height AS cover_media_height,
        c.cover_video_url,
        c.cover_icon,
        sm.sha256 AS social_media_sha256,
        c.source_id,
        c.body_blocks_json,
        c.body_html
    FROM contents c
    LEFT JOIN media_assets cm ON cm.id = c.cover_media_id
    LEFT JOIN media_assets sm ON sm.id = c.social_media_id
"#;

pub async fn list_published_post_summaries(
    pool: &SqlitePool,
    limit: Option<i64>,
) -> anyhow::Result<Vec<PostSummaryRow>> {
    let rows = match limit {
        Some(n) => {
            sqlx::query_as::<_, PostSummaryRow>(
                "SELECT id, slug, title, description, status, published_at, modified_at \
                 FROM contents \
                 WHERE kind = 'post' AND status = 'published' \
                 ORDER BY published_at DESC, slug ASC \
                 LIMIT ?",
            )
            .bind(n)
            .fetch_all(pool)
            .await?
        }
        None => {
            sqlx::query_as::<_, PostSummaryRow>(
                "SELECT id, slug, title, description, status, published_at, modified_at \
                 FROM contents \
                 WHERE kind = 'post' AND status = 'published' \
                 ORDER BY published_at DESC, slug ASC",
            )
            .fetch_all(pool)
            .await?
        }
    };
    Ok(rows)
}

pub async fn list_published_post_sitemap_entries(
    pool: &SqlitePool,
) -> anyhow::Result<Vec<SitemapEntry>> {
    let rows = sqlx::query_as::<_, SitemapEntry>(
        "SELECT slug, status, published_at, modified_at \
         FROM contents \
         WHERE kind = 'post' AND status = 'published' \
         ORDER BY published_at DESC, slug ASC",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn list_published_page_sitemap_entries(
    pool: &SqlitePool,
) -> anyhow::Result<Vec<SitemapEntry>> {
    let rows = sqlx::query_as::<_, SitemapEntry>(
        "SELECT slug, status, published_at, modified_at \
         FROM contents \
         WHERE kind = 'page' AND status = 'published' \
         ORDER BY slug ASC",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn get_published_post_by_slug(
    pool: &SqlitePool,
    slug: &str,
) -> anyhow::Result<Option<ContentRow>> {
    let sql = format!(
        "{CONTENT_SELECT} WHERE c.kind = 'post' AND c.status = 'published' AND c.slug = ? LIMIT 1"
    );
    let row = sqlx::query_as::<_, ContentRow>(&sql)
        .bind(slug)
        .fetch_optional(pool)
        .await?;
    Ok(row)
}

pub async fn get_published_page_by_slug(
    pool: &SqlitePool,
    slug: &str,
) -> anyhow::Result<Option<ContentRow>> {
    let sql = format!(
        "{CONTENT_SELECT} WHERE c.kind = 'page' AND c.status = 'published' AND c.slug = ? LIMIT 1"
    );
    let row = sqlx::query_as::<_, ContentRow>(&sql)
        .bind(slug)
        .fetch_optional(pool)
        .await?;
    Ok(row)
}

pub async fn get_media_by_sha256(
    pool: &SqlitePool,
    sha256: &str,
) -> anyhow::Result<Option<MediaAssetRow>> {
    let row = sqlx::query_as::<_, MediaAssetRow>(
        "SELECT id, sha256, storage_path, mime_type, width, height, dominant_tint, alt_default, created_at \
         FROM media_assets WHERE sha256 = ? LIMIT 1",
    )
    .bind(sha256)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn list_books(pool: &SqlitePool) -> anyhow::Result<Vec<BookRow>> {
    let rows = sqlx::query_as::<_, BookRow>(
        r#"
        SELECT
            b.id,
            b.title,
            b.author,
            b.rating,
            b.is_favorite,
            b.is_read,
            b.date_read,
            m.sha256 AS cover_media_sha256,
            b.external_cover_url,
            b.source_id
        FROM books b
        LEFT JOIN media_assets m ON m.id = b.cover_media_id
        ORDER BY (b.date_read IS NULL) ASC, b.date_read DESC, b.title ASC, b.id ASC
        "#,
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn list_tools(pool: &SqlitePool) -> anyhow::Result<Vec<ToolRow>> {
    let rows = sqlx::query_as::<_, ToolRow>(
        r#"
        SELECT
            t.id,
            t.public_record_id,
            t.public_file_id,
            t.name,
            t.description,
            t.platform,
            t.link,
            t.is_affiliate,
            t.sort_key,
            m.sha256 AS icon_media_sha256,
            t.external_icon_url,
            t.icon_tint,
            t.source_id
        FROM tools t
        LEFT JOIN media_assets m ON m.id = t.icon_media_id
        ORDER BY t.sort_key DESC, t.id ASC
        "#,
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn find_tool_by_public_ids(
    pool: &SqlitePool,
    record_id: &str,
    file_id: &str,
) -> anyhow::Result<Option<ToolRow>> {
    let row = sqlx::query_as::<_, ToolRow>(
        r#"
        SELECT
            t.id,
            t.public_record_id,
            t.public_file_id,
            t.name,
            t.description,
            t.platform,
            t.link,
            t.is_affiliate,
            t.sort_key,
            m.sha256 AS icon_media_sha256,
            t.external_icon_url,
            t.icon_tint,
            t.source_id
        FROM tools t
        LEFT JOIN media_assets m ON m.id = t.icon_media_id
        WHERE t.public_record_id = ? AND t.public_file_id = ?
        LIMIT 1
        "#,
    )
    .bind(record_id)
    .bind(file_id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn list_important_bookmarks(
    pool: &SqlitePool,
    limit: i64,
) -> anyhow::Result<Vec<BookmarkRow>> {
    let rows = sqlx::query_as::<_, BookmarkRow>(
        r#"
        SELECT
            b.id,
            b.title,
            b.excerpt,
            b.link,
            b.bookmark_type,
            m.sha256 AS cover_media_sha256,
            b.cover_url,
            b.created_at,
            b.is_important,
            b.source_id
        FROM bookmarks b
        LEFT JOIN media_assets m ON m.id = b.cover_media_id
        WHERE b.is_important = 1
        ORDER BY b.created_at DESC, b.id ASC
        LIMIT ?
        "#,
    )
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn list_photos(pool: &SqlitePool) -> anyhow::Result<Vec<PhotoRow>> {
    let rows = sqlx::query_as::<_, PhotoRow>(
        r#"
        SELECT
            p.id,
            p.trip_name,
            m.sha256 AS media_sha256,
            p.external_url,
            COALESCE(p.width, m.width) AS width,
            COALESCE(p.height, m.height) AS height,
            p.caption,
            p.taken_at,
            p.source_id
        FROM photos p
        LEFT JOIN media_assets m ON m.id = p.media_id
        ORDER BY p.trip_name ASC, (p.taken_at IS NULL) ASC, p.taken_at ASC, p.id ASC
        "#,
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}
