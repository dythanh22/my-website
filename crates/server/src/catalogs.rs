use chrono::{DateTime, NaiveDate, Utc};
use serde::Serialize;
use std::collections::BTreeMap;

use crate::db::{BookRow, BookmarkRow, PhotoRow, ToolRow};

pub const TOOL_PLATFORM_TABS: &[(&str, &str, &[&str], &str)] = &[
    (
        "Desktop",
        "Desktop",
        &["Desktop", "Linux", "Mac", "Windows"],
        "No desktop apps here yet.",
    ),
    (
        "CLI",
        "CLI & Dev",
        &["CLI", "Dev", "Self-hosted"],
        "No CLI or dev tools here yet.",
    ),
    (
        "Browser",
        "Browser",
        &["Browser", "Chrome", "Firefox", "Safari"],
        "No browser extensions here yet.",
    ),
    (
        "Mobile",
        "Mobile",
        &["Mobile", "Android", "iOS"],
        "No mobile apps here yet.",
    ),
    ("Web", "Web", &["Web"], "No web tools here yet."),
];

const EXPIRING_HOSTS: &[&str] = &[
    "airtableusercontent.com",
    "dl.airtable.com",
    "prod-files-secure.s3.us-west-2.amazonaws.com",
    "prod-files-secure.s3.amazonaws.com",
    "secure.notion-static.com",
    "file.notion.so",
    "www.notion.so",
    "notion.so",
];

pub fn is_expiring_cover_url(raw: &str) -> bool {
    let Ok(parsed) = url::Url::parse(raw) else {
        return true;
    };
    let Some(host) = parsed.host_str() else {
        return true;
    };
    EXPIRING_HOSTS
        .iter()
        .any(|h| host == *h || host.ends_with(&format!(".{h}")))
}

pub fn durable_cover_url(raw: Option<&str>) -> Option<String> {
    let url = sanitize_external_https_url(raw)?;
    if is_expiring_cover_url(&url) {
        return None;
    }
    Some(url)
}

/// Validates an external HTTPS URL, rejecting non-https schemes, control characters, or malformed URLs.
pub fn sanitize_external_https_url(raw: Option<&str>) -> Option<String> {
    let s = raw?.trim();
    if s.is_empty() || s.chars().any(|c| c.is_control()) {
        return None;
    }
    let parsed = url::Url::parse(s).ok()?;
    if parsed.scheme() != "https" || parsed.host_str().is_none() {
        return None;
    }
    Some(parsed.into())
}

/// Validates an image URL for SSR `<img src>`: allows local `/media/<64-hex>` or valid `https://` URLs only.
pub fn sanitize_image_url(raw: Option<&str>) -> Option<String> {
    let s = raw?.trim();
    if let Some(hex_part) = s.strip_prefix("/media/")
        && hex_part.len() == 64
        && hex_part
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Some(s.to_string());
    }
    sanitize_external_https_url(Some(s))
}

/// Validates an external link URL (`https://`, `http://`, or relative `/...`).
pub fn sanitize_link_url(raw: &str) -> String {
    let s = raw.trim();
    if s.starts_with('/') && !s.starts_with("//") && !s.chars().any(|c| c.is_control()) {
        return s.to_string();
    }
    if let Ok(parsed) = url::Url::parse(s)
        && matches!(parsed.scheme(), "https" | "http")
        && parsed.host_str().is_some()
    {
        return parsed.into();
    }
    "#".to_string()
}

pub fn normalize_cover_text(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

pub fn url_encode_component(input: &str) -> String {
    url::form_urlencoded::byte_serialize(input.as_bytes()).collect()
}

pub fn book_cover_proxy_path(title: &str, author: &str) -> String {
    let mut ser = url::form_urlencoded::Serializer::new(String::new());
    ser.append_pair("title", title);
    if !author.trim().is_empty() {
        ser.append_pair("author", author);
    }
    format!("/api/book-cover?{}", ser.finish())
}

pub fn is_valid_record_id(id: &str) -> bool {
    id.len() == 17 && id.starts_with("rec") && id[3..].bytes().all(|b| b.is_ascii_alphanumeric())
}

pub fn is_valid_file_id(id: &str) -> bool {
    id.len() == 17 && id.starts_with("att") && id[3..].bytes().all(|b| b.is_ascii_alphanumeric())
}

pub fn tool_icon_proxy_path(record_id: &str, file_id: &str) -> Option<String> {
    if !is_valid_record_id(record_id) || !is_valid_file_id(file_id) {
        return None;
    }
    let mut ser = url::form_urlencoded::Serializer::new(String::new());
    ser.append_pair("record", record_id);
    ser.append_pair("file", file_id);
    Some(format!("/api/tool-icon?{}", ser.finish()))
}

#[derive(Debug, Serialize)]
pub struct BookCardView {
    pub id: String,
    pub title: String,
    pub author: String,
    pub rating: i64,
    pub is_favorite: bool,
    pub is_read: bool,
    pub date_read: Option<String>,
    pub date_relative: String,
    pub goodreads_url: String,
    pub proxy_cover_url: String,
    pub durable_cover_url: String,
    pub eager: bool,
    pub high_priority: bool,
}

fn compare_books_desc(a: &BookRow, b: &BookRow) -> std::cmp::Ordering {
    match (&a.date_read, &b.date_read) {
        (Some(da), Some(db)) => db.cmp(da).then_with(|| a.title.cmp(&b.title)),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => a.title.cmp(&b.title).then_with(|| a.id.cmp(&b.id)),
    }
}

pub fn partition_books(
    books: &[BookRow],
    format_rel: impl Fn(Option<&str>) -> String,
) -> (Vec<BookCardView>, Vec<BookCardView>) {
    let mut read_books: Vec<&BookRow> = books.iter().filter(|b| b.is_read).collect();
    read_books.sort_by(|a, b| compare_books_desc(a, b));

    let mut fav_books: Vec<&BookRow> = books.iter().filter(|b| b.is_favorite).collect();
    fav_books.sort_by(|a, b| compare_books_desc(a, b));

    let map_list = |list: Vec<&BookRow>| -> Vec<BookCardView> {
        list.into_iter()
            .enumerate()
            .map(|(idx, b)| BookCardView {
                id: b.id.clone(),
                title: b.title.clone(),
                author: b.author.clone(),
                rating: b.rating.unwrap_or(0).clamp(0, 5),
                is_favorite: b.is_favorite,
                is_read: b.is_read,
                date_read: b.date_read.clone(),
                date_relative: format_rel(b.date_read.as_deref()),
                goodreads_url: format!(
                    "https://www.goodreads.com/search?utf8=%E2%9C%93&q={}",
                    url_encode_component(&b.title)
                ),
                proxy_cover_url: book_cover_proxy_path(&b.title, &b.author),
                durable_cover_url: durable_cover_url(b.external_cover_url.as_deref())
                    .unwrap_or_default(),
                eager: idx < 6,
                high_priority: idx < 2,
            })
            .collect()
    };

    (map_list(read_books), map_list(fav_books))
}

#[derive(Debug, Serialize)]
pub struct ToolCardView {
    pub id: String,
    pub name: String,
    pub description: String,
    pub link: String,
    pub icon_url: Option<String>,
    pub icon_tint: String,
}

#[derive(Debug, Serialize)]
pub struct ToolTabView {
    pub id: String,
    pub label: String,
    pub empty_title: String,
    pub empty_description: String,
    pub tools: Vec<ToolCardView>,
}

pub fn group_tools_by_tabs(tools: &[ToolRow]) -> Vec<ToolTabView> {
    TOOL_PLATFORM_TABS
        .iter()
        .map(|&(id, label, allowed_platforms, empty_title)| {
            let mut matched: Vec<&ToolRow> = tools
                .iter()
                .filter(|t| allowed_platforms.contains(&t.platform.as_str()))
                .collect();
            matched.sort_by(|a, b| b.sort_key.cmp(&a.sort_key).then_with(|| a.id.cmp(&b.id)));

            let items = matched
                .into_iter()
                .map(|t| ToolCardView {
                    id: t.id.clone(),
                    name: t.name.clone(),
                    description: t.description.clone(),
                    link: sanitize_link_url(&t.link),
                    icon_url: if t.icon_media_sha256.is_some() || t.external_icon_url.is_some() {
                        tool_icon_proxy_path(&t.public_record_id, &t.public_file_id)
                    } else {
                        None
                    },
                    icon_tint: t.icon_tint.clone().unwrap_or_else(|| "#94a3b8".to_string()),
                })
                .collect();

            ToolTabView {
                id: id.to_string(),
                label: label.to_string(),
                empty_title: empty_title.to_string(),
                empty_description: "I haven’t listed any.".to_string(),
                tools: items,
            }
        })
        .collect()
}

#[derive(Debug, Serialize)]
pub struct BookmarkCardView {
    pub id: String,
    pub title: String,
    pub excerpt: String,
    pub link: String,
    pub bookmark_type: String,
    pub cover_src: Option<String>,
    pub created_at: String,
    pub created_relative: String,
    pub eager: bool,
}

pub fn map_bookmarks(
    rows: &[BookmarkRow],
    format_rel: impl Fn(Option<&str>) -> String,
) -> Vec<BookmarkCardView> {
    rows.iter()
        .enumerate()
        .map(|(idx, b)| {
            let cover_src = b
                .cover_media_sha256
                .as_ref()
                .map(|sha| format!("/media/{sha}"))
                .and_then(|s| sanitize_image_url(Some(&s)))
                .or_else(|| sanitize_image_url(b.cover_url.as_deref()));
            BookmarkCardView {
                id: b.id.clone(),
                title: b.title.clone(),
                excerpt: b.excerpt.clone(),
                link: sanitize_link_url(&b.link),
                bookmark_type: b.bookmark_type.clone(),
                cover_src,
                created_at: b.created_at.clone(),
                created_relative: format_rel(Some(&b.created_at)),
                eager: idx < 3,
            }
        })
        .collect()
}

#[derive(Debug, Clone, Serialize)]
pub struct PhotoTileView {
    pub id: String,
    pub index: usize,
    pub image_url: String,
    pub alt: String,
    pub caption: String,
    pub width: i64,
    pub height: i64,
    pub eager: bool,
    pub high_priority: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct PhotoTripView {
    pub trip: String,
    pub slug: String,
    pub photos_json: String,
    pub columns: [Vec<PhotoTileView>; 3],
}

fn parse_photo_timestamp(raw: Option<&str>) -> Option<i64> {
    let s = raw?.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some(dt.with_timezone(&Utc).timestamp_millis());
    }
    if let Ok(d) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        let dt = d.and_hms_opt(0, 0, 0)?;
        return Some(dt.and_utc().timestamp_millis());
    }
    None
}

/// Dual ordering matching `lib/notion/photos.ts`:
/// - Trips ordered by latest photo timestamp DESC (ties alphabetically, undated trips last)
/// - Photos inside each trip ordered by taken_at ASC (undated photos last)
/// - Distributed round-robin (`index % 3`) across 3 columns.
pub fn group_photos_by_trip(rows: &[PhotoRow]) -> Vec<PhotoTripView> {
    let mut by_trip: BTreeMap<String, Vec<&PhotoRow>> = BTreeMap::new();
    for p in rows {
        by_trip.entry(p.trip_name.clone()).or_default().push(p);
    }

    struct TripBucket<'a> {
        trip: String,
        latest_ts: Option<i64>,
        photos: Vec<&'a PhotoRow>,
    }

    let mut buckets: Vec<TripBucket<'_>> = by_trip
        .into_iter()
        .map(|(trip, mut items)| {
            items.sort_by(|a, b| {
                let ta = parse_photo_timestamp(a.taken_at.as_deref());
                let tb = parse_photo_timestamp(b.taken_at.as_deref());
                match (ta, tb) {
                    (Some(x), Some(y)) => x.cmp(&y).then_with(|| a.id.cmp(&b.id)),
                    (Some(_), None) => std::cmp::Ordering::Less,
                    (None, Some(_)) => std::cmp::Ordering::Greater,
                    (None, None) => a.id.cmp(&b.id),
                }
            });
            let latest_ts = items
                .iter()
                .filter_map(|p| parse_photo_timestamp(p.taken_at.as_deref()))
                .max();
            TripBucket {
                trip,
                latest_ts,
                photos: items,
            }
        })
        .collect();

    buckets.sort_by(|a, b| match (a.latest_ts, b.latest_ts) {
        (Some(x), Some(y)) => y.cmp(&x).then_with(|| a.trip.cmp(&b.trip)),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => a.trip.cmp(&b.trip),
    });

    buckets
        .into_iter()
        .enumerate()
        .map(|(trip_idx, bucket)| {
            let prioritize_first_row = trip_idx == 0;
            let mut columns: [Vec<PhotoTileView>; 3] = [Vec::new(), Vec::new(), Vec::new()];
            let mut lightbox_items = Vec::with_capacity(bucket.photos.len());

            for (idx, p) in bucket.photos.into_iter().enumerate() {
                let image_url = p
                    .media_sha256
                    .as_ref()
                    .map(|sha| format!("/media/{sha}"))
                    .and_then(|s| sanitize_image_url(Some(&s)))
                    .or_else(|| sanitize_image_url(p.external_url.as_deref()))
                    .unwrap_or_default();
                if image_url.is_empty() {
                    continue;
                }
                let alt = p
                    .caption
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| bucket.trip.clone());
                let caption = p.caption.clone().unwrap_or_default();
                let tile = PhotoTileView {
                    id: p.id.clone(),
                    index: idx,
                    image_url: image_url.clone(),
                    alt: alt.clone(),
                    caption: caption.clone(),
                    width: p.width.unwrap_or(800),
                    height: p.height.unwrap_or(600),
                    eager: prioritize_first_row && idx < 3,
                    high_priority: prioritize_first_row && idx == 0,
                };
                lightbox_items.push(serde_json::json!({
                    "url": image_url,
                    "alt": alt,
                    "caption": caption,
                }));
                columns[idx % 3].push(tile);
            }

            let slug: String = bucket
                .trip
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() {
                        c.to_ascii_lowercase()
                    } else {
                        '-'
                    }
                })
                .collect();

            PhotoTripView {
                trip: bucket.trip,
                slug,
                photos_json: serde_json::to_string(&lightbox_items).unwrap_or_else(|_| "[]".into()),
                columns,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn books_filter_is_asymmetric_and_sorts_undated_last() {
        let rows = vec![
            BookRow {
                id: "1".into(),
                title: "Read Dated".into(),
                author: "A".into(),
                rating: Some(5),
                is_favorite: true,
                is_read: true,
                date_read: Some("2026-08-15".into()),
                cover_media_sha256: None,
                external_cover_url: None,
                source_id: None,
            },
            BookRow {
                id: "2".into(),
                title: "Read Undated".into(),
                author: "B".into(),
                rating: Some(4),
                is_favorite: false,
                is_read: true,
                date_read: None,
                cover_media_sha256: None,
                external_cover_url: None,
                source_id: None,
            },
            BookRow {
                id: "3".into(),
                title: "Fav Unread".into(),
                author: "C".into(),
                rating: Some(5),
                is_favorite: true,
                is_read: false,
                date_read: Some("2026-09-20".into()),
                cover_media_sha256: None,
                external_cover_url: None,
                source_id: None,
            },
        ];

        let (all, favs) = partition_books(&rows, |_| "recently".into());
        assert_eq!(
            all.iter().map(|b| b.title.as_str()).collect::<Vec<_>>(),
            vec!["Read Dated", "Read Undated"]
        );
        assert_eq!(
            favs.iter().map(|b| b.title.as_str()).collect::<Vec<_>>(),
            vec!["Fav Unread", "Read Dated"]
        );
    }

    #[test]
    fn tools_map_platforms_to_neutral_tabs() {
        let rows = vec![
            ToolRow {
                id: "1".into(),
                public_record_id: "rec00000000000001".into(),
                public_file_id: "att00000000000001".into(),
                name: "Android App".into(),
                description: "".into(),
                platform: "Android".into(),
                link: "https://example.com".into(),
                is_affiliate: false,
                sort_key: 10,
                icon_media_sha256: None,
                external_icon_url: None,
                icon_tint: None,
                source_id: None,
            },
            ToolRow {
                id: "2".into(),
                public_record_id: "rec00000000000002".into(),
                public_file_id: "att00000000000002".into(),
                name: "Chrome Ext".into(),
                description: "".into(),
                platform: "Chrome".into(),
                link: "https://example.com".into(),
                is_affiliate: false,
                sort_key: 20,
                icon_media_sha256: None,
                external_icon_url: None,
                icon_tint: None,
                source_id: None,
            },
            ToolRow {
                id: "3".into(),
                public_record_id: "rec00000000000003".into(),
                public_file_id: "att00000000000003".into(),
                name: "Linux App".into(),
                description: "".into(),
                platform: "Linux".into(),
                link: "https://example.com".into(),
                is_affiliate: false,
                sort_key: 30,
                icon_media_sha256: None,
                external_icon_url: None,
                icon_tint: None,
                source_id: None,
            },
        ];
        let tabs = group_tools_by_tabs(&rows);
        let desktop = tabs.iter().find(|t| t.id == "Desktop").unwrap();
        assert_eq!(desktop.tools.len(), 1);
        assert_eq!(desktop.tools[0].name, "Linux App");
        let browser = tabs.iter().find(|t| t.id == "Browser").unwrap();
        assert_eq!(browser.tools.len(), 1);
        assert_eq!(browser.tools[0].name, "Chrome Ext");
        let mobile = tabs.iter().find(|t| t.id == "Mobile").unwrap();
        assert_eq!(mobile.tools.len(), 1);
        assert_eq!(mobile.tools[0].name, "Android App");
    }

    #[test]
    fn photos_dual_ordering_trips_desc_photos_asc_undated_last() {
        let rows = vec![
            PhotoRow {
                id: "p1".into(),
                trip_name: "Kyoto".into(),
                media_sha256: Some("a".repeat(64)),
                external_url: None,
                width: Some(800),
                height: Some(500),
                caption: Some("Later".into()),
                taken_at: Some("2026-10-05".into()),
                source_id: None,
            },
            PhotoRow {
                id: "p2".into(),
                trip_name: "Kyoto".into(),
                media_sha256: Some("b".repeat(64)),
                external_url: None,
                width: Some(600),
                height: Some(900),
                caption: Some("Earlier".into()),
                taken_at: Some("2026-10-01".into()),
                source_id: None,
            },
            PhotoRow {
                id: "p3".into(),
                trip_name: "Kyoto".into(),
                media_sha256: Some("c".repeat(64)),
                external_url: None,
                width: Some(800),
                height: Some(600),
                caption: Some("Undated".into()),
                taken_at: None,
                source_id: None,
            },
            PhotoRow {
                id: "p4".into(),
                trip_name: "Alps".into(),
                media_sha256: Some("d".repeat(64)),
                external_url: None,
                width: Some(800),
                height: Some(600),
                caption: Some("Summer".into()),
                taken_at: Some("2026-07-14".into()),
                source_id: None,
            },
        ];

        let trips = group_photos_by_trip(&rows);
        assert_eq!(trips[0].trip, "Kyoto");
        assert_eq!(trips[1].trip, "Alps");
        // Inside Kyoto: index 0 -> col 0 (Earlier), index 1 -> col 1 (Later), index 2 -> col 2 (Undated)
        assert_eq!(trips[0].columns[0][0].caption, "Earlier");
        assert_eq!(trips[0].columns[1][0].caption, "Later");
        assert_eq!(trips[0].columns[2][0].caption, "Undated");
    }
}
