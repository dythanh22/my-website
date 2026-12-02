use super::*;
use crate::catalogs::{TOOL_PLATFORM_TABS, sanitize_external_https_url, sanitize_link_url};
use sqlx::QueryBuilder;
use std::collections::BTreeMap;

type Values = BTreeMap<String, String>;

// Only these identifiers enter SQL. Request data is always passed as bound parameters.
type Field = (&'static str, &'static str, &'static str);
struct Collection {
    table: &'static str,
    label: &'static str,
    singular: &'static str,
    fields: &'static [Field],
    media: &'static str,
}

fn collection(section: &str) -> Option<Collection> {
    let (table, label, singular, media, fields): (_, _, _, _, &[Field]) = match section {
        "books" => (
            "books",
            "Books",
            "book",
            "cover_media_id",
            &[
                ("title", "Title", "required"),
                ("author", "Author", "text"),
                ("rating", "Rating (0–5)", "rating"),
                ("date_read", "Date read", "date-text"),
                ("is_read", "Read", "check"),
                ("is_favorite", "Favorite", "check"),
                ("external_cover_url", "Cover URL", "image-url"),
            ],
        ),
        "bookmarks" => (
            "bookmarks",
            "Bookmarks",
            "bookmark",
            "cover_media_id",
            &[
                ("title", "Title", "required"),
                ("link", "Link", "link"),
                ("excerpt", "Description", "textarea"),
                ("bookmark_type", "Type", "required"),
                ("is_important", "Show on Bookmarks", "check"),
                ("cover_url", "Cover URL", "image-url"),
            ],
        ),
        "tools" => (
            "tools",
            "Tools",
            "tool",
            "icon_media_id",
            &[
                ("name", "Name", "required"),
                ("link", "Link", "link"),
                ("description", "Description", "textarea"),
                ("platform", "Platform", "platform"),
                ("sort_key", "Display priority", "integer"),
                ("is_affiliate", "Affiliate link", "check"),
                ("external_icon_url", "Icon URL", "image-url"),
            ],
        ),
        "photos" => (
            "photos",
            "Photos",
            "photo",
            "media_id",
            &[
                ("trip_name", "Trip", "required"),
                ("caption", "Caption", "textarea"),
                ("taken_at", "Date taken", "date-text"),
                ("external_url", "Image URL", "image-url"),
            ],
        ),
        _ => return None,
    };
    Some(Collection {
        table,
        label,
        singular,
        fields,
        media,
    })
}

impl Collection {
    fn path(&self) -> String {
        format!("/admin/collections/{}", self.table)
    }

    // The same snapshot is compared in the final write to catch concurrent edits.
    fn snapshot_sql(&self) -> String {
        let columns = self.fields.iter().map(|f| f.0).chain([self.media]);
        let pairs = columns
            .map(|c| format!("'{c}', COALESCE(CAST({c} AS TEXT), '')"))
            .collect::<Vec<_>>();
        format!("json_object({})", pairs.join(", "))
    }

    fn defaults(&self) -> Values {
        let mut v = Values::new();
        for (key, _, _) in self.fields {
            let value = match *key {
                "bookmark_type" => "link",
                "platform" => "Web",
                "sort_key" => "0",
                "is_important" | "is_read" => "1",
                _ => "",
            };
            v.insert(key.to_string(), value.into());
        }
        v
    }
}

fn db_error(err: sqlx::Error) -> Response {
    tracing::error!(error = %err, "Admin collection query failed");
    no_store(StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

#[derive(Debug, Serialize)]
struct CollectionListItem {
    id: String,
    title: String,
    meta: String,
    badge: String,
    badge_kind: String,
    thumb_url: String,
}

type BookListRow = (
    String,
    String,
    String,
    Option<i64>,
    bool,
    bool,
    Option<String>,
);
type PhotoListRow = (
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
);

fn format_domain(raw_url: &str) -> String {
    url::Url::parse(raw_url)
        .ok()
        .and_then(|u| {
            u.host_str()
                .map(|h| h.trim_start_matches("www.").to_string())
        })
        .unwrap_or_default()
}

pub async fn list(
    State(state): State<Arc<AppState>>,
    Path(section): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_admin(&state, &headers).await {
        return resp;
    }
    let Some(c) = collection(&section) else {
        return no_store(render_not_found(&state));
    };

    let items: Vec<CollectionListItem> = match c.table {
        "books" => {
            let rows: Vec<BookListRow> = match sqlx::query_as(
                    "SELECT b.id, b.title, COALESCE(b.author, ''), b.rating, b.is_read, b.is_favorite, m.sha256 \
                     FROM books b \
                     LEFT JOIN media_assets m ON m.id = b.cover_media_id \
                     ORDER BY b.title COLLATE NOCASE, b.id",
                )
                .fetch_all(&state.pool)
                .await
                {
                    Ok(r) => r,
                    Err(err) => return db_error(err),
                };
            rows.into_iter()
                .map(|(id, title, author, rating, is_read, is_fav, sha)| {
                    let mut parts = Vec::new();
                    if !author.trim().is_empty() {
                        parts.push(author);
                    }
                    if let Some(r) = rating.filter(|&r| r > 0) {
                        parts.push(format!("★ {r}/5"));
                    }
                    if !is_read {
                        parts.push("To read".into());
                    }
                    CollectionListItem {
                        id,
                        title,
                        meta: parts.join(" · "),
                        badge: if is_fav {
                            "Favorite".into()
                        } else if !is_read {
                            "Unread".into()
                        } else {
                            String::new()
                        },
                        badge_kind: if is_fav {
                            "published".into()
                        } else {
                            "draft".into()
                        },
                        thumb_url: sha.map(|s| format!("/media/{s}")).unwrap_or_default(),
                    }
                })
                .collect()
        }
        "bookmarks" => {
            let rows: Vec<(String, String, String, String, bool)> = match sqlx::query_as(
                "SELECT id, title, link, bookmark_type, is_important \
                 FROM bookmarks \
                 ORDER BY title COLLATE NOCASE, id",
            )
            .fetch_all(&state.pool)
            .await
            {
                Ok(r) => r,
                Err(err) => return db_error(err),
            };
            rows.into_iter()
                .map(|(id, title, link, btype, is_important)| {
                    let mut parts = Vec::new();
                    let host = format_domain(&link);
                    if !host.is_empty() {
                        parts.push(host);
                    }
                    if !btype.trim().is_empty() {
                        parts.push(btype);
                    }
                    CollectionListItem {
                        id,
                        title,
                        meta: parts.join(" · "),
                        badge: if is_important {
                            String::new()
                        } else {
                            "Hidden".into()
                        },
                        badge_kind: "draft".into(),
                        thumb_url: String::new(),
                    }
                })
                .collect()
        }
        "tools" => {
            let rows: Vec<(String, String, String, i64, bool, Option<String>)> =
                match sqlx::query_as(
                    "SELECT t.id, t.name, t.platform, t.sort_key, t.is_affiliate, m.sha256 \
                     FROM tools t \
                     LEFT JOIN media_assets m ON m.id = t.icon_media_id \
                     ORDER BY t.sort_key DESC, t.name COLLATE NOCASE, t.id",
                )
                .fetch_all(&state.pool)
                .await
                {
                    Ok(r) => r,
                    Err(err) => return db_error(err),
                };
            rows.into_iter()
                .map(|(id, title, platform, sort_key, is_affiliate, sha)| {
                    let mut parts = vec![format!("Priority {sort_key}")];
                    if is_affiliate {
                        parts.push("Affiliate".into());
                    }
                    CollectionListItem {
                        id,
                        title,
                        meta: parts.join(" · "),
                        badge: platform,
                        badge_kind: "neutral".into(),
                        thumb_url: sha.map(|s| format!("/media/{s}")).unwrap_or_default(),
                    }
                })
                .collect()
        }
        "photos" => {
            let rows: Vec<PhotoListRow> = match sqlx::query_as(
                "SELECT p.id, p.trip_name, COALESCE(p.caption, ''), COALESCE(p.taken_at, ''), \
                            m.sha256, p.external_url \
                     FROM photos p \
                     LEFT JOIN media_assets m ON m.id = p.media_id \
                     ORDER BY p.trip_name COLLATE NOCASE, p.taken_at DESC, p.id",
            )
            .fetch_all(&state.pool)
            .await
            {
                Ok(r) => r,
                Err(err) => return db_error(err),
            };
            rows.into_iter()
                .map(|(id, trip_name, caption, taken_at, sha, ext_url)| {
                    let title = if caption.trim().is_empty() {
                        trip_name.clone()
                    } else {
                        format!("{trip_name} · {caption}")
                    };
                    let date_part: String = taken_at.chars().take(10).collect();
                    let thumb_url = sha
                        .map(|s| format!("/media/{s}"))
                        .or_else(|| ext_url.filter(|u| u.starts_with("https://")))
                        .unwrap_or_default();
                    CollectionListItem {
                        id,
                        title,
                        meta: date_part,
                        badge: String::new(),
                        badge_kind: "neutral".into(),
                        thumb_url,
                    }
                })
                .collect()
        }
        _ => Vec::new(),
    };

    let mut ctx = admin_context(&state, &c.path(), c.label);
    ctx.insert("label", c.label);
    ctx.insert("singular", c.singular);
    ctx.insert("path", &c.path());
    ctx.insert("items", &items);
    render_admin_template(&state, "admin_collection_list.html", &ctx, StatusCode::OK)
}

struct Entry {
    id: String,
    snapshot: String,
    version: String,
    values: Values,
}

async fn entry(state: &AppState, c: &Collection, id: String) -> Result<Entry, StatusCode> {
    if id == "new" {
        return Ok(Entry {
            id,
            snapshot: String::new(),
            version: String::new(),
            values: c.defaults(),
        });
    }
    let sql = format!("SELECT {} FROM {} WHERE id = ?", c.snapshot_sql(), c.table);
    let snapshot: String = sqlx::query_scalar(&sql)
        .bind(&id)
        .fetch_optional(&state.pool)
        .await
        .map_err(|err| {
            tracing::error!(error = %err, "Could not read collection entry");
            StatusCode::INTERNAL_SERVER_ERROR
        })?
        .ok_or(StatusCode::NOT_FOUND)?;
    let values = serde_json::from_str(&snapshot).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Entry {
        id,
        version: sha256_hex(snapshot.as_bytes()),
        snapshot,
        values,
    })
}

fn form(
    state: &AppState,
    c: &Collection,
    e: &Entry,
    csrf: &str,
    status: StatusCode,
    error: &str,
) -> Response {
    let mut ctx = admin_context(state, &c.path(), c.label);
    ctx.insert("path", &c.path());
    ctx.insert("label", c.label);
    ctx.insert("singular", c.singular);
    ctx.insert("fields", c.fields);
    ctx.insert("values", &e.values);
    ctx.insert(
        "platforms",
        &TOOL_PLATFORM_TABS
            .iter()
            .flat_map(|t| t.2.iter())
            .collect::<Vec<_>>(),
    );
    ctx.insert("id", &e.id);
    ctx.insert("version", &e.version);
    ctx.insert(
        "has_image",
        &e.values.get(c.media).is_some_and(|v| !v.is_empty()),
    );
    ctx.insert("error", error);
    ctx.insert("csrf_token", csrf);
    render_admin_template(state, "admin_collection_form.html", &ctx, status)
}

pub async fn edit(
    State(state): State<Arc<AppState>>,
    Path((section, id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let auth = match require_admin(&state, &headers).await {
        Ok(auth) => auth,
        Err(resp) => return resp,
    };
    let Some(c) = collection(&section) else {
        return no_store(render_not_found(&state));
    };
    match entry(&state, &c, id).await {
        Ok(e) => form(&state, &c, &e, &auth.session.csrf_token, StatusCode::OK, ""),
        Err(status) => no_store(status.into_response()),
    }
}

fn valid_field(kind: &str, v: &str) -> bool {
    match kind {
        "required" => !v.is_empty(),
        "link" => sanitize_link_url(v) != "#",
        "image-url" => v.is_empty() || sanitize_external_https_url(Some(v)).is_some(),
        "rating" => v.is_empty() || v.parse::<u8>().is_ok_and(|n| n <= 5),
        "integer" => v.parse::<i64>().is_ok(),
        "platform" => TOOL_PLATFORM_TABS.iter().any(|t| t.2.contains(&v)),
        "date-text" => {
            v.is_empty()
                || chrono::NaiveDate::parse_from_str(v, "%Y-%m-%d").is_ok()
                || DateTime::parse_from_rfc3339(v).is_ok()
        }
        _ => true,
    }
}

pub async fn save(
    State(state): State<Arc<AppState>>,
    Path((section, id)): Path<(String, String)>,
    headers: HeaderMap,
    mut data: Multipart,
) -> Response {
    let auth = match require_admin(&state, &headers).await {
        Ok(auth) => auth,
        Err(resp) => return resp,
    };
    let Some(c) = collection(&section) else {
        return no_store(render_not_found(&state));
    };
    let mut e = match entry(&state, &c, id).await {
        Ok(e) => e,
        Err(status) => return no_store(status.into_response()),
    };
    let mut fields = Values::new();
    let mut upload = None;
    loop {
        let field = match data.next_field().await {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(err) => return no_store(err.into_response()),
        };
        let name = field.name().unwrap_or("").to_owned();
        if name == "image" {
            match field.bytes().await {
                Ok(bytes) if !bytes.is_empty() => upload = Some(bytes.to_vec()),
                Ok(_) => {}
                Err(err) => return no_store(err.into_response()),
            }
        } else {
            match field.text().await {
                Ok(v) => {
                    fields.insert(name, v.trim().to_string());
                }
                Err(err) => return no_store(err.into_response()),
            }
        }
    }
    let csrf = &auth.session.csrf_token;
    if let Err(resp) = require_csrf(&auth, fields.get("csrf_token").map(String::as_str)) {
        return resp;
    }
    let new = e.id == "new";
    let stale = || {
        no_store(
            (
                StatusCode::CONFLICT,
                "This entry changed. Reload it before saving or deleting.",
            )
                .into_response(),
        )
    };
    if !new && fields.get("version") != Some(&e.version) {
        return stale();
    }
    if fields.get("action").is_some_and(|v| v == "delete") {
        if new {
            return no_store(StatusCode::BAD_REQUEST.into_response());
        }
        let sql = format!(
            "DELETE FROM {} WHERE id = ? AND {} = ?",
            c.table,
            c.snapshot_sql()
        );
        return match sqlx::query(&sql)
            .bind(&e.id)
            .bind(&e.snapshot)
            .execute(&state.pool)
            .await
        {
            Ok(r) if r.rows_affected() == 1 => no_store(Redirect::to(&c.path()).into_response()),
            Ok(_) => stale(),
            Err(err) => db_error(err),
        };
    }
    let mut error = None;
    for &(key, label, kind) in c.fields {
        let v = if kind == "check" {
            if fields.contains_key(key) {
                "1".into()
            } else {
                "0".into()
            }
        } else {
            fields.remove(key).unwrap_or_default()
        };
        if !valid_field(kind, &v) {
            error.get_or_insert_with(|| format!("Check the value for {label}."));
        }
        e.values.insert(key.into(), v);
    }
    let remove_image = fields.contains_key("remove_image");
    let has_media = !remove_image && e.values.get(c.media).is_some_and(|v| !v.is_empty());
    if c.table == "photos" && upload.is_none() && !has_media && e.values["external_url"].is_empty()
    {
        error = Some("Choose a photo or enter an HTTPS image URL.".into());
    }
    if let Some(msg) = error {
        return form(&state, &c, &e, csrf, StatusCode::BAD_REQUEST, &msg);
    }

    let mut changes: BTreeMap<&str, Option<String>> = c
        .fields
        .iter()
        .map(|&(key, _, kind)| {
            let v = e.values[key].clone();
            let optional = matches!(kind, "rating" | "date-text" | "image-url");
            (
                key,
                if optional && v.is_empty() {
                    None
                } else {
                    Some(v)
                },
            )
        })
        .collect();
    if remove_image {
        changes.insert(c.media, None);
        if c.table == "photos" {
            changes.insert("width", None);
            changes.insert("height", None);
        }
    }
    if let Some(bytes) = upload {
        let image = match process_and_store_upload(
            &state.media_pipeline,
            &state.pool,
            &state.config.media_dir,
            bytes,
            e.values.get("caption").map(String::as_str),
        )
        .await
        {
            Ok(image) => image,
            Err(err) => {
                return form(
                    &state,
                    &c,
                    &e,
                    csrf,
                    StatusCode::BAD_REQUEST,
                    &err.to_string(),
                );
            }
        };
        changes.insert(c.media, Some(image.id));
        if c.table == "photos" {
            changes.insert("width", Some(image.width.to_string()));
            changes.insert("height", Some(image.height.to_string()));
        }
    }
    let mut sql = QueryBuilder::new(String::new());
    if new {
        changes.insert("id", Some(Uuid::new_v4().to_string()));
        if c.table == "bookmarks" {
            changes.insert("created_at", Some(Utc::now().to_rfc3339()));
        }
        if c.table == "tools" {
            for (key, prefix) in [("public_record_id", "rec"), ("public_file_id", "att")] {
                changes.insert(key, Some(format!("{prefix}{}", random_hex(7))));
            }
        }
        sql.push(format!(
            "INSERT INTO {} ({}) VALUES (",
            c.table,
            changes.keys().copied().collect::<Vec<_>>().join(", ")
        ));
        let mut args = sql.separated(", ");
        for v in changes.values() {
            args.push_bind(v);
        }
        sql.push(")");
    } else {
        sql.push(format!("UPDATE {} SET ", c.table));
        let mut args = sql.separated(", ");
        for (key, v) in &changes {
            args.push(format!("{key} = ")).push_bind_unseparated(v);
        }
        sql.push(" WHERE id = ")
            .push_bind(&e.id)
            .push(format!(" AND {} = ", c.snapshot_sql()))
            .push_bind(&e.snapshot);
    }
    match sql.build().execute(&state.pool).await {
        Ok(r) if r.rows_affected() == 1 => no_store(Redirect::to(&c.path()).into_response()),
        Ok(_) => stale(),
        Err(err) => db_error(err),
    }
}

pub async fn page_preview(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_admin(&state, &headers).await {
        return resp;
    }
    match fetch_content_by_id(&state.pool, &id).await {
        Ok(Some(page)) if page.kind == "page" => {
            let mut ctx = admin_context(&state, &format!("/admin/pages/{id}/preview"), &page.title);
            ctx.insert("page", &page);
            render_admin_template(&state, "standalone_page.html", &ctx, StatusCode::OK)
        }
        Ok(_) => no_store(render_not_found(&state)),
        Err(_) => no_store(render_error_page(&state, StatusCode::INTERNAL_SERVER_ERROR)),
    }
}

pub async fn page_delete(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    axum::Form(fields): axum::Form<HashMap<String, String>>,
) -> Response {
    let auth = match require_admin(&state, &headers).await {
        Ok(auth) => auth,
        Err(resp) => return resp,
    };
    if let Err(resp) = require_csrf(&auth, fields.get("csrf_token").map(String::as_str)) {
        return resp;
    }
    let result = sqlx::query(
        "DELETE FROM contents WHERE id = ? AND kind = 'page' AND COALESCE(modified_at, '') = ?",
    )
    .bind(id)
    .bind(fields.get("expected_modified_at"))
    .execute(&state.pool)
    .await;
    match result {
        Ok(r) if r.rows_affected() == 1 => no_store(Redirect::to("/admin").into_response()),
        Ok(_) => no_store(
            (
                StatusCode::CONFLICT,
                "Page changed or already deleted. Reload the dashboard.",
            )
                .into_response(),
        ),
        Err(err) => db_error(err),
    }
}
