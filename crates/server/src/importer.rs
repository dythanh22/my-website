use anyhow::{Context, bail};
use chrono::Utc;
use image::ImageReader;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use std::collections::HashMap;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use uuid::Uuid;

use crate::content::{ContentBlock, render_blocks_html};

#[derive(Debug, Deserialize)]
pub struct FixtureFile {
    #[serde(default)]
    pub posts: Vec<FixturePost>,
    #[serde(default)]
    pub pages: Vec<FixturePage>,
    #[serde(default)]
    pub books: Vec<FixtureBook>,
    #[serde(default)]
    pub tools: Vec<FixtureTool>,
    #[serde(default)]
    pub bookmarks: Vec<FixtureBookmark>,
    #[serde(default)]
    pub photos: Vec<FixturePhoto>,
}

#[derive(Debug, Deserialize)]
pub struct FixturePost {
    pub id: String,
    pub slug: String,
    pub title: String,
    pub description: Option<String>,
    pub status: String,
    #[serde(rename = "isFeatured", default)]
    pub is_featured: bool,
    #[serde(rename = "publishDate")]
    pub publish_date: String,
    #[serde(rename = "modifiedDate")]
    pub modified_date: Option<String>,
    #[serde(rename = "coverImage")]
    pub cover_image: Option<String>,
    #[serde(rename = "coverVideo")]
    pub cover_video: Option<String>,
    #[serde(rename = "socialImage")]
    pub social_image: Option<String>,
    #[serde(rename = "coverIcon")]
    pub cover_icon: Option<String>,
    #[serde(default)]
    pub blocks: Vec<ContentBlock>,
}

#[derive(Debug, Deserialize)]
pub struct FixturePage {
    pub id: String,
    pub slug: String,
    pub title: String,
    pub description: Option<String>,
    #[serde(rename = "isPublished", default)]
    pub is_published: bool,
    #[serde(rename = "showNavigation", default)]
    pub show_navigation: bool,
    #[serde(default)]
    pub blocks: Vec<ContentBlock>,
}

#[derive(Debug, Deserialize)]
pub struct FixtureBook {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub author: String,
    pub rating: Option<i64>,
    #[serde(default)]
    pub favorite: bool,
    #[serde(default)]
    pub read: bool,
    #[serde(rename = "dateRead")]
    pub date_read: Option<String>,
    #[serde(rename = "coverMedia")]
    pub cover_media: Option<String>,
    #[serde(rename = "externalCoverUrl")]
    pub external_cover_url: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct FixtureTool {
    #[serde(rename = "recordId")]
    pub record_id: String,
    #[serde(rename = "fileId")]
    pub file_id: String,
    pub id: i64,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub platform: String,
    pub link: String,
    #[serde(default)]
    pub affiliate: bool,
    #[serde(rename = "iconMedia")]
    pub icon_media: Option<String>,
    #[serde(rename = "externalIconUrl")]
    pub external_icon_url: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct FixtureBookmark {
    #[serde(rename = "_id")]
    pub id: i64,
    pub title: String,
    #[serde(default)]
    pub excerpt: String,
    pub link: String,
    #[serde(rename = "type", default = "default_bookmark_type")]
    pub bookmark_type: String,
    #[serde(rename = "coverMedia")]
    pub cover_media: Option<String>,
    #[serde(rename = "coverUrl")]
    pub cover_url: Option<String>,
    pub created: String,
    #[serde(default = "default_true")]
    pub important: bool,
}

fn default_bookmark_type() -> String {
    "link".to_string()
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize)]
pub struct FixturePhoto {
    pub id: String,
    pub trip: String,
    pub media: Option<String>,
    #[serde(rename = "externalUrl")]
    pub external_url: Option<String>,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub caption: Option<String>,
    pub date: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ImportReport {
    pub media_upserted: usize,
    pub posts_upserted: usize,
    pub pages_upserted: usize,
    pub books_upserted: usize,
    pub tools_upserted: usize,
    pub bookmarks_upserted: usize,
    pub photos_upserted: usize,
}

fn detect_mime_and_ext(filename: &str, bytes: &[u8]) -> (&'static str, &'static str) {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        ("image/png", "png")
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        ("image/jpeg", "jpg")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        ("image/webp", "webp")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        ("image/gif", "gif")
    } else if filename.ends_with(".png") {
        ("image/png", "png")
    } else if filename.ends_with(".jpg") || filename.ends_with(".jpeg") {
        ("image/jpeg", "jpg")
    } else {
        ("application/octet-stream", "bin")
    }
}

fn measure_image_dimensions(bytes: &[u8]) -> Option<(i64, i64)> {
    let reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let (w, h) = reader.into_dimensions().ok()?;
    Some((w as i64, h as i64))
}

/// Computes a light-vibrant accent hex tint from icon bytes (matching `tool-tint.ts` intent).
pub fn extract_light_vibrant_tint(bytes: &[u8]) -> Option<String> {
    let reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let img = reader.decode().ok()?;
    let small = img.thumbnail(32, 32).to_rgba8();

    let mut best_score = -1.0f32;
    let mut best_rgb = (100u8, 160u8, 220u8);
    let mut sum_r = 0u64;
    let mut sum_g = 0u64;
    let mut sum_b = 0u64;
    let mut count = 0u64;

    for px in small.pixels() {
        let [r, g, b, a] = px.0;
        if a < 128 {
            continue;
        }
        sum_r += r as u64;
        sum_g += g as u64;
        sum_b += b as u64;
        count += 1;

        let rf = r as f32 / 255.0;
        let gf = g as f32 / 255.0;
        let bf = b as f32 / 255.0;
        let max_c = rf.max(gf).max(bf);
        let min_c = rf.min(gf).min(bf);
        let delta = max_c - min_c;
        let luma = (max_c + min_c) * 0.5;
        let sat = if delta == 0.0 {
            0.0
        } else {
            delta / (1.0 - (2.0 * luma - 1.0).abs())
        };
        // Prefer bright, vibrant tones similar to node-vibrant's LightVibrant swatch
        let luma_score = 1.0 - (luma - 0.68).abs();
        let score = sat * 0.65 + luma_score * 0.35;
        if score > best_score {
            best_score = score;
            best_rgb = (r, g, b);
        }
    }

    if count == 0 {
        return None;
    }

    let (r, g, b) = if best_score > 0.25 {
        best_rgb
    } else {
        (
            (sum_r / count) as u8,
            (sum_g / count) as u8,
            (sum_b / count) as u8,
        )
    };
    Some(format!("#{r:02x}{g:02x}{b:02x}"))
}

/// Imports fixtures atomically and idempotently into SQLite, staging media files by SHA-256 first.
/// On any validation/IO failure before commit, staged temp files are cleaned and prior DB state stays intact.
pub async fn import_fixtures(
    pool: &SqlitePool,
    fixtures_path: &Path,
    source_media_dir: &Path,
    dest_media_dir: &Path,
) -> anyhow::Result<ImportReport> {
    import_with_overwrite(pool, fixtures_path, source_media_dir, dest_media_dir, true).await
}

pub async fn import_with_overwrite(
    pool: &SqlitePool,
    fixtures_path: &Path,
    source_media_dir: &Path,
    dest_media_dir: &Path,
    overwrite_existing: bool,
) -> anyhow::Result<ImportReport> {
    let raw = fs::read_to_string(fixtures_path)
        .with_context(|| format!("Failed to read fixtures at {}", fixtures_path.display()))?;
    let fixture: FixtureFile = serde_json::from_str(&raw)
        .with_context(|| format!("Invalid fixture JSON at {}", fixtures_path.display()))?;

    fs::create_dir_all(dest_media_dir).with_context(|| {
        format!(
            "Failed to create media directory {}",
            dest_media_dir.display()
        )
    })?;

    // Collect all referenced media filenames across posts, pages, books, tools, bookmarks, photos
    let mut media_names = Vec::new();
    for post in &fixture.posts {
        if let Some(m) = &post.cover_image {
            media_names.push(m.clone());
        }
        if let Some(m) = &post.social_image {
            media_names.push(m.clone());
        }
        for blk in &post.blocks {
            if let ContentBlock::Image { media, .. } = blk {
                media_names.push(media.clone());
            }
        }
    }
    for page in &fixture.pages {
        for blk in &page.blocks {
            if let ContentBlock::Image { media, .. } = blk {
                media_names.push(media.clone());
            }
        }
    }
    for book in &fixture.books {
        if let Some(m) = &book.cover_media {
            media_names.push(m.clone());
        }
    }
    for tool in &fixture.tools {
        if let Some(m) = &tool.icon_media {
            media_names.push(m.clone());
        }
    }
    for bm in &fixture.bookmarks {
        if let Some(m) = &bm.cover_media {
            media_names.push(m.clone());
        }
    }
    for photo in &fixture.photos {
        if let Some(m) = &photo.media {
            media_names.push(m.clone());
        }
    }
    media_names.sort();
    media_names.dedup();

    struct StagedMedia {
        name: String,
        sha256: String,
        storage_path: String,
        mime_type: String,
        width: Option<i64>,
        height: Option<i64>,
        dominant_tint: Option<String>,
        tmp_path: Option<PathBuf>,
        final_path: PathBuf,
    }

    let mut staged: Vec<StagedMedia> = Vec::with_capacity(media_names.len());
    let mut created_tmps: Vec<PathBuf> = Vec::new();

    // Stage all media to temp files first; clean up any temp files if an error aborts staging
    for name in media_names {
        let src = source_media_dir.join(&name);
        if !src.exists() {
            for tmp in &created_tmps {
                let _ = fs::remove_file(tmp);
            }
            bail!("Referenced fixture media file missing: {}", src.display());
        }
        let bytes = match fs::read(&src) {
            Ok(b) => b,
            Err(err) => {
                for tmp in &created_tmps {
                    let _ = fs::remove_file(tmp);
                }
                return Err(err).with_context(|| format!("Failed to read {}", src.display()));
            }
        };
        let sha256 = hex::encode(Sha256::digest(&bytes));
        let (mime, ext) = detect_mime_and_ext(&name, &bytes);
        let dims = measure_image_dimensions(&bytes);
        let tint = extract_light_vibrant_tint(&bytes);
        let rel_path = format!("{sha256}.{ext}");
        let final_path = dest_media_dir.join(&rel_path);

        let tmp_path = if !final_path.exists() {
            let tp = dest_media_dir.join(format!(".{sha256}.{}.tmp", Uuid::new_v4()));
            if let Err(err) = fs::write(&tp, &bytes) {
                for old in &created_tmps {
                    let _ = fs::remove_file(old);
                }
                return Err(err).with_context(|| format!("Failed writing {}", tp.display()));
            }
            created_tmps.push(tp.clone());
            Some(tp)
        } else {
            None
        };

        staged.push(StagedMedia {
            name,
            sha256,
            storage_path: rel_path,
            mime_type: mime.to_string(),
            width: dims.map(|(w, _)| w),
            height: dims.map(|(_, h)| h),
            dominant_tint: tint,
            tmp_path,
            final_path,
        });
    }

    // Move staged media into final content-addressed paths before committing DB references
    for item in &staged {
        if let Some(tp) = &item.tmp_path {
            fs::rename(tp, &item.final_path).with_context(|| {
                format!(
                    "Failed moving temp media {} -> {}",
                    tp.display(),
                    item.final_path.display()
                )
            })?;
        }
    }

    // Short atomic SQLite transaction
    let mut tx = pool.begin().await?;
    let now = Utc::now().to_rfc3339();

    let mut media_id_by_name: HashMap<String, String> = HashMap::new();
    let mut media_meta_by_name: HashMap<String, (String, Option<i64>, Option<i64>)> =
        HashMap::new();
    let mut media_tint_by_name: HashMap<String, Option<String>> = HashMap::new();

    for m in &staged {
        let existing_id: Option<(String,)> =
            sqlx::query_as("SELECT id FROM media_assets WHERE sha256 = ?")
                .bind(&m.sha256)
                .fetch_optional(&mut *tx)
                .await?;

        let media_id = if let Some((id,)) = existing_id {
            sqlx::query(
                "UPDATE media_assets SET storage_path = ?, mime_type = ?, width = ?, height = ?, dominant_tint = ? WHERE id = ?",
            )
            .bind(&m.storage_path)
            .bind(&m.mime_type)
            .bind(m.width)
            .bind(m.height)
            .bind(&m.dominant_tint)
            .bind(&id)
            .execute(&mut *tx)
            .await?;
            id
        } else {
            let new_id = Uuid::new_v4().to_string();
            sqlx::query(
                "INSERT INTO media_assets (id, sha256, storage_path, mime_type, width, height, dominant_tint, created_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(&new_id)
            .bind(&m.sha256)
            .bind(&m.storage_path)
            .bind(&m.mime_type)
            .bind(m.width)
            .bind(m.height)
            .bind(&m.dominant_tint)
            .bind(&now)
            .execute(&mut *tx)
            .await?;
            new_id
        };

        media_id_by_name.insert(m.name.clone(), media_id);
        media_meta_by_name.insert(m.name.clone(), (m.sha256.clone(), m.width, m.height));
        media_tint_by_name.insert(m.name.clone(), m.dominant_tint.clone());
    }

    let mut report = ImportReport {
        media_upserted: staged.len(),
        posts_upserted: 0,
        pages_upserted: 0,
        books_upserted: 0,
        tools_upserted: 0,
        bookmarks_upserted: 0,
        photos_upserted: 0,
    };

    for post in &fixture.posts {
        let status = if post.status.eq_ignore_ascii_case("published") {
            "published"
        } else {
            "draft"
        };
        let description = post.description.clone().filter(|s| !s.trim().is_empty());
        let blocks_json = serde_json::to_string(&post.blocks)?;
        let body_html = render_blocks_html(&post.blocks, &media_meta_by_name);
        let cover_media_id = post
            .cover_image
            .as_ref()
            .and_then(|n| media_id_by_name.get(n))
            .cloned();
        let social_media_id = post
            .social_image
            .as_ref()
            .and_then(|n| media_id_by_name.get(n))
            .cloned();

        report.posts_upserted += sqlx::query(
            r#"
            INSERT INTO contents (
                id, kind, slug, title, description, status, published_at, modified_at,
                is_featured, show_navigation, cover_media_id, cover_video_url, cover_icon,
                social_media_id, source_id, body_blocks_json, body_html
            ) VALUES (?, 'post', ?, ?, ?, ?, ?, ?, ?, 0, ?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(source_id) DO UPDATE SET
                slug = excluded.slug,
                title = excluded.title,
                description = excluded.description,
                status = excluded.status,
                published_at = excluded.published_at,
                modified_at = excluded.modified_at,
                is_featured = excluded.is_featured,
                cover_media_id = excluded.cover_media_id,
                cover_video_url = excluded.cover_video_url,
                cover_icon = excluded.cover_icon,
                social_media_id = excluded.social_media_id,
                body_blocks_json = excluded.body_blocks_json,
                body_html = excluded.body_html
            WHERE ?
            "#,
        )
        .bind(&post.id)
        .bind(&post.slug)
        .bind(&post.title)
        .bind(&description)
        .bind(status)
        .bind(&post.publish_date)
        .bind(post.modified_date.as_deref().unwrap_or(&post.publish_date))
        .bind(if post.is_featured { 1 } else { 0 })
        .bind(&cover_media_id)
        .bind(&post.cover_video)
        .bind(&post.cover_icon)
        .bind(&social_media_id)
        .bind(&post.id)
        .bind(&blocks_json)
        .bind(&body_html)
        .bind(overwrite_existing)
        .execute(&mut *tx)
        .await?
        .rows_affected() as usize;
    }

    for page in &fixture.pages {
        let status = if page.is_published {
            "published"
        } else {
            "draft"
        };
        let description = page.description.clone().filter(|s| !s.trim().is_empty());
        let blocks_json = serde_json::to_string(&page.blocks)?;
        let body_html = render_blocks_html(&page.blocks, &media_meta_by_name);

        report.pages_upserted += sqlx::query(
            r#"
            INSERT INTO contents (
                id, kind, slug, title, description, status, published_at, modified_at,
                is_featured, show_navigation, cover_media_id, cover_video_url, cover_icon,
                social_media_id, source_id, body_blocks_json, body_html
            ) VALUES (?, 'page', ?, ?, ?, ?, NULL, NULL, 0, ?, NULL, NULL, NULL, NULL, ?, ?, ?)
            ON CONFLICT(source_id) DO UPDATE SET
                slug = excluded.slug,
                title = excluded.title,
                description = excluded.description,
                status = excluded.status,
                show_navigation = excluded.show_navigation,
                body_blocks_json = excluded.body_blocks_json,
                body_html = excluded.body_html
            WHERE ?
            "#,
        )
        .bind(&page.id)
        .bind(&page.slug)
        .bind(&page.title)
        .bind(&description)
        .bind(status)
        .bind(if page.show_navigation { 1 } else { 0 })
        .bind(&page.id)
        .bind(&blocks_json)
        .bind(&body_html)
        .bind(overwrite_existing)
        .execute(&mut *tx)
        .await?
        .rows_affected() as usize;
    }

    for book in &fixture.books {
        let cover_media_id = book
            .cover_media
            .as_ref()
            .and_then(|n| media_id_by_name.get(n))
            .cloned();

        report.books_upserted += sqlx::query(
            r#"
            INSERT INTO books (
                id, title, author, rating, is_favorite, is_read, date_read,
                cover_media_id, external_cover_url, source_id
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(source_id) DO UPDATE SET
                title = excluded.title,
                author = excluded.author,
                rating = excluded.rating,
                is_favorite = excluded.is_favorite,
                is_read = excluded.is_read,
                date_read = excluded.date_read,
                cover_media_id = excluded.cover_media_id,
                external_cover_url = excluded.external_cover_url
            WHERE ?
            "#,
        )
        .bind(&book.id)
        .bind(&book.title)
        .bind(&book.author)
        .bind(book.rating)
        .bind(if book.favorite { 1 } else { 0 })
        .bind(if book.read { 1 } else { 0 })
        .bind(&book.date_read)
        .bind(&cover_media_id)
        .bind(&book.external_cover_url)
        .bind(&book.id)
        .bind(overwrite_existing)
        .execute(&mut *tx)
        .await?
        .rows_affected() as usize;
    }

    for tool in &fixture.tools {
        let icon_media_id = tool
            .icon_media
            .as_ref()
            .and_then(|n| media_id_by_name.get(n))
            .cloned();
        let icon_tint = tool
            .icon_media
            .as_ref()
            .and_then(|n| media_tint_by_name.get(n).cloned())
            .flatten();

        report.tools_upserted += sqlx::query(
            r#"
            INSERT INTO tools (
                id, public_record_id, public_file_id, name, description, platform,
                link, is_affiliate, sort_key, icon_media_id, external_icon_url, icon_tint, source_id
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(source_id) DO UPDATE SET
                public_record_id = excluded.public_record_id,
                public_file_id = excluded.public_file_id,
                name = excluded.name,
                description = excluded.description,
                platform = excluded.platform,
                link = excluded.link,
                is_affiliate = excluded.is_affiliate,
                sort_key = excluded.sort_key,
                icon_media_id = excluded.icon_media_id,
                external_icon_url = excluded.external_icon_url,
                icon_tint = excluded.icon_tint
            WHERE ?
            "#,
        )
        .bind(&tool.record_id)
        .bind(&tool.record_id)
        .bind(&tool.file_id)
        .bind(&tool.name)
        .bind(&tool.description)
        .bind(&tool.platform)
        .bind(&tool.link)
        .bind(if tool.affiliate { 1 } else { 0 })
        .bind(tool.id)
        .bind(&icon_media_id)
        .bind(&tool.external_icon_url)
        .bind(&icon_tint)
        .bind(&tool.record_id)
        .bind(overwrite_existing)
        .execute(&mut *tx)
        .await?
        .rows_affected() as usize;
    }

    for bm in &fixture.bookmarks {
        let cover_media_id = bm
            .cover_media
            .as_ref()
            .and_then(|n| media_id_by_name.get(n))
            .cloned();
        let source_id = format!("raindrop-{}", bm.id);

        report.bookmarks_upserted += sqlx::query(
            r#"
            INSERT INTO bookmarks (
                id, title, excerpt, link, bookmark_type, cover_media_id, cover_url,
                created_at, is_important, source_id
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(source_id) DO UPDATE SET
                title = excluded.title,
                excerpt = excluded.excerpt,
                link = excluded.link,
                bookmark_type = excluded.bookmark_type,
                cover_media_id = excluded.cover_media_id,
                cover_url = excluded.cover_url,
                created_at = excluded.created_at,
                is_important = excluded.is_important
            WHERE ?
            "#,
        )
        .bind(&source_id)
        .bind(&bm.title)
        .bind(&bm.excerpt)
        .bind(&bm.link)
        .bind(&bm.bookmark_type)
        .bind(&cover_media_id)
        .bind(&bm.cover_url)
        .bind(&bm.created)
        .bind(if bm.important { 1 } else { 0 })
        .bind(&source_id)
        .bind(overwrite_existing)
        .execute(&mut *tx)
        .await?
        .rows_affected() as usize;
    }

    for photo in &fixture.photos {
        let media_id = photo
            .media
            .as_ref()
            .and_then(|n| media_id_by_name.get(n))
            .cloned();
        let (meta_w, meta_h) = photo
            .media
            .as_ref()
            .and_then(|n| media_meta_by_name.get(n))
            .map(|(_, w, h)| (*w, *h))
            .unwrap_or((None, None));
        let width = photo.width.or(meta_w);
        let height = photo.height.or(meta_h);

        report.photos_upserted += sqlx::query(
            r#"
            INSERT INTO photos (
                id, trip_name, media_id, external_url, width, height, caption, taken_at, source_id
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(source_id) DO UPDATE SET
                trip_name = excluded.trip_name,
                media_id = excluded.media_id,
                external_url = excluded.external_url,
                width = excluded.width,
                height = excluded.height,
                caption = excluded.caption,
                taken_at = excluded.taken_at
            WHERE ?
            "#,
        )
        .bind(&photo.id)
        .bind(&photo.trip)
        .bind(&media_id)
        .bind(&photo.external_url)
        .bind(width)
        .bind(height)
        .bind(&photo.caption)
        .bind(&photo.date)
        .bind(&photo.id)
        .bind(overwrite_existing)
        .execute(&mut *tx)
        .await?
        .rows_affected() as usize;
    }

    tx.commit().await?;

    Ok(report)
}
