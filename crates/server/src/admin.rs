use anyhow::{Context, anyhow, bail};
use argon2::password_hash::SaltString;
use argon2::password_hash::rand_core::OsRng as ArgonOsRng;
use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier};
use axum::body::Body;
use axum::extract::{ConnectInfo, Multipart, Path, State};
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Nonce};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use rand::RngCore;
use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlx::{FromRow, SqlitePool};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use subtle::ConstantTimeEq;
use tera::Context as TeraContext;
use totp_rs::{Algorithm, Secret, TOTP};
use uuid::Uuid;

use crate::AppState;
use crate::content::{ContentBlock, RichTextRun, render_blocks_html};
use crate::db::ContentRow;
use crate::feeds::refresh_rss_cache;
use crate::media_pipeline::{MAX_UPLOAD_BYTES, process_and_store_upload};
use crate::og::clear_og_cache_dir;
use crate::rate_limit::resolve_client_ip;
use crate::routes::{base_context, render_blog_post_response, render_error_page, render_not_found};

pub mod collections;

const SESSION_COOKIE_NAME: &str = "admin_session";
const SESSION_TTL_HOURS: i64 = 12;
const LOGIN_LIMIT: usize = 10;
const LOGIN_WINDOW: Duration = Duration::from_secs(15 * 60);
const TOTP_LIMIT: usize = 10;
const TOTP_WINDOW: Duration = Duration::from_secs(15 * 60);

#[derive(Debug, Clone, FromRow)]
pub struct AdminUserRow {
    pub id: String,
    pub username: String,
    pub password_hash: String,
    pub totp_enabled: i64,
    pub totp_secret_enc: Option<String>,
    pub recovery_codes_json: String,
}

#[derive(Debug, Clone, FromRow)]
pub struct AdminSessionRow {
    pub session_hash: String,
    pub user_id: String,
    pub csrf_token: String,
    pub mfa_verified: i64,
    pub expires_at: String,
}

#[derive(Debug, Clone)]
pub struct AuthenticatedAdmin {
    pub session: AdminSessionRow,
    pub user: AdminUserRow,
}

#[derive(Debug, Clone, FromRow, Serialize)]
pub struct BookSuggestionRow {
    pub id: String,
    pub title: String,
    pub author: String,
    pub message: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Serialize)]
struct AdminPostListItem {
    id: String,
    kind: String,
    slug: String,
    title: String,
    status: String,
    published_at: String,
    modified_at: String,
    updated_label: String,
    edit_url: String,
    preview_url: String,
    public_url: String,
}

fn no_store(mut res: Response) -> Response {
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

fn render_admin_template(
    state: &AppState,
    template: &str,
    ctx: &TeraContext,
    status: StatusCode,
) -> Response {
    let res = match state.tera.render(template, ctx) {
        Ok(html) => (status, Html(html)).into_response(),
        Err(err) => {
            tracing::error!(template = %template, error = %err, "Failed rendering admin template");
            render_error_page(state, StatusCode::INTERNAL_SERVER_ERROR)
        }
    };
    no_store(res)
}

fn admin_context(state: &AppState, active_path: &str, title: &str) -> TeraContext {
    let mut ctx = base_context(state, active_path);
    ctx.insert("page_title", title);
    ctx.insert("meta_description", "Site administration");
    ctx.insert("canonical_url", &state.config.absolute_url(active_path));
    ctx.insert("robots", "noindex, nofollow");
    ctx
}

fn sha256_hex(input: &[u8]) -> String {
    hex::encode(Sha256::digest(input))
}

fn random_hex(num_bytes: usize) -> String {
    let mut buf = vec![0u8; num_bytes];
    rand::rngs::OsRng.fill_bytes(&mut buf);
    hex::encode(buf)
}

pub fn constant_time_str_eq(a: &str, b: &str) -> bool {
    if a.is_empty() || b.is_empty() {
        return false;
    }
    let ha = Sha256::digest(a.as_bytes());
    let hb = Sha256::digest(b.as_bytes());
    bool::from(ha.as_slice().ct_eq(hb.as_slice()))
}

pub fn hash_password(password: &str) -> anyhow::Result<String> {
    if password.len() < 8 {
        bail!("Password must be at least 8 characters long");
    }
    let salt = SaltString::generate(&mut ArgonOsRng);
    let hash = Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map_err(|e| anyhow!("Argon2 hashing failed: {e}"))?
        .to_string();
    Ok(hash)
}

pub fn verify_password(password: &str, stored_hash: &str) -> bool {
    let Ok(parsed) = PasswordHash::new(stored_hash) else {
        return false;
    };
    Argon2::default()
        .verify_password(password.as_bytes(), &parsed)
        .is_ok()
}

pub async fn create_or_update_admin_user(
    pool: &SqlitePool,
    username: &str,
    password: &str,
) -> anyhow::Result<String> {
    let clean_user = username.trim();
    if clean_user.is_empty() || clean_user.len() > 64 {
        bail!("Username must be between 1 and 64 characters");
    }
    let password_hash = hash_password(password)?;
    let now = Utc::now().to_rfc3339();

    let existing: Option<(String,)> =
        sqlx::query_as("SELECT id FROM admin_users WHERE username = ? LIMIT 1")
            .bind(clean_user)
            .fetch_optional(pool)
            .await?;

    if let Some((id,)) = existing {
        sqlx::query("UPDATE admin_users SET password_hash = ?, updated_at = ? WHERE id = ?")
            .bind(&password_hash)
            .bind(&now)
            .bind(&id)
            .execute(pool)
            .await?;
        Ok(id)
    } else {
        let id = Uuid::new_v4().to_string();
        sqlx::query(
            r#"
            INSERT INTO admin_users (id, username, password_hash, totp_enabled, totp_secret_enc, recovery_codes_json, created_at, updated_at)
            VALUES (?, ?, ?, 0, NULL, '[]', ?, ?)
            "#,
        )
        .bind(&id)
        .bind(clean_user)
        .bind(&password_hash)
        .bind(&now)
        .bind(&now)
        .execute(pool)
        .await?;
        Ok(id)
    }
}

pub fn encrypt_totp_secret(key: &[u8; 32], secret_bytes: &[u8]) -> anyhow::Result<String> {
    let cipher = ChaCha20Poly1305::new(key.into());
    let mut nonce_bytes = [0u8; 12];
    rand::rngs::OsRng.fill_bytes(&mut nonce_bytes);
    let nonce = Nonce::from_slice(&nonce_bytes);
    let ciphertext = cipher
        .encrypt(nonce, secret_bytes)
        .map_err(|_| anyhow!("Failed encrypting TOTP secret"))?;
    let mut payload = Vec::with_capacity(12 + ciphertext.len());
    payload.extend_from_slice(&nonce_bytes);
    payload.extend_from_slice(&ciphertext);
    Ok(BASE64.encode(payload))
}

pub fn decrypt_totp_secret(key: &[u8; 32], encoded: &str) -> anyhow::Result<Vec<u8>> {
    let raw = BASE64
        .decode(encoded.trim())
        .context("Invalid base64 TOTP payload")?;
    if raw.len() <= 12 {
        bail!("Encrypted TOTP payload too short");
    }
    let (nonce_bytes, ciphertext) = raw.split_at(12);
    let cipher = ChaCha20Poly1305::new(key.into());
    cipher
        .decrypt(Nonce::from_slice(nonce_bytes), ciphertext)
        .map_err(|_| anyhow!("Failed decrypting TOTP secret (check ADMIN_TOTP_KEY)"))
}

pub fn generate_totp_secret_base32() -> String {
    let mut secret_bytes = vec![0u8; 20];
    rand::rngs::OsRng.fill_bytes(&mut secret_bytes);
    Secret::Raw(secret_bytes).to_encoded().to_string()
}

pub fn verify_totp_code(secret_bytes: &[u8], code: &str) -> bool {
    let cleaned: String = code.chars().filter(|c| c.is_ascii_digit()).collect();
    if cleaned.len() != 6 {
        return false;
    }
    let Ok(totp) = TOTP::new(Algorithm::SHA1, 6, 1, 30, secret_bytes.to_vec()) else {
        return false;
    };
    totp.check_current(&cleaned).unwrap_or(false)
}

pub fn generate_recovery_codes(count: usize) -> (Vec<String>, Vec<String>) {
    let mut plaintext = Vec::with_capacity(count);
    let mut hashes = Vec::with_capacity(count);
    for _ in 0..count {
        let mut bytes = [0u8; 5];
        rand::rngs::OsRng.fill_bytes(&mut bytes);
        let hex_code = hex::encode(bytes).to_uppercase();
        let formatted = format!("{}-{}", &hex_code[..5], &hex_code[5..]);
        let normalized = normalize_recovery_code(&formatted);
        hashes.push(sha256_hex(normalized.as_bytes()));
        plaintext.push(formatted);
    }
    (plaintext, hashes)
}

fn normalize_recovery_code(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

fn extract_session_cookie(headers: &HeaderMap) -> Option<String> {
    for val in headers.get_all(header::COOKIE) {
        let Ok(s) = val.to_str() else {
            continue;
        };
        for part in s.split(';') {
            let trimmed = part.trim();
            if let Some(token) = trimmed.strip_prefix(&format!("{SESSION_COOKIE_NAME}="))
                && !token.is_empty()
            {
                return Some(token.to_string());
            }
        }
    }
    None
}

fn build_session_cookie(token: &str, secure: bool, max_age_secs: i64) -> String {
    let mut cookie = format!(
        "{SESSION_COOKIE_NAME}={token}; HttpOnly; Path=/admin; SameSite=Lax; Max-Age={max_age_secs}"
    );
    if secure {
        cookie.push_str("; Secure");
    }
    cookie
}

async fn create_session(
    pool: &SqlitePool,
    user_id: &str,
    mfa_verified: bool,
) -> anyhow::Result<(String, AdminSessionRow)> {
    let raw_token = random_hex(32);
    let session_hash = sha256_hex(raw_token.as_bytes());
    let csrf_token = random_hex(24);
    let now = Utc::now();
    let expires_at = (now + ChronoDuration::hours(SESSION_TTL_HOURS)).to_rfc3339();
    let created_at = now.to_rfc3339();
    let mfa_flag = if mfa_verified { 1 } else { 0 };

    sqlx::query(
        r#"
        INSERT INTO admin_sessions (session_hash, user_id, csrf_token, mfa_verified, expires_at, created_at)
        VALUES (?, ?, ?, ?, ?, ?)
        "#,
    )
    .bind(&session_hash)
    .bind(user_id)
    .bind(&csrf_token)
    .bind(mfa_flag)
    .bind(&expires_at)
    .bind(&created_at)
    .execute(pool)
    .await?;

    Ok((
        raw_token,
        AdminSessionRow {
            session_hash,
            user_id: user_id.to_string(),
            csrf_token,
            mfa_verified: mfa_flag,
            expires_at,
        },
    ))
}

async fn load_session(state: &AppState, headers: &HeaderMap) -> Option<AuthenticatedAdmin> {
    let raw_token = extract_session_cookie(headers)?;
    let session_hash = sha256_hex(raw_token.as_bytes());

    let session = sqlx::query_as::<_, AdminSessionRow>(
        "SELECT session_hash, user_id, csrf_token, mfa_verified, expires_at \
         FROM admin_sessions WHERE session_hash = ? LIMIT 1",
    )
    .bind(&session_hash)
    .fetch_optional(&state.pool)
    .await
    .ok()??;

    let expires = DateTime::parse_from_rfc3339(&session.expires_at)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))?;
    if expires <= Utc::now() {
        let _ = sqlx::query("DELETE FROM admin_sessions WHERE session_hash = ?")
            .bind(&session_hash)
            .execute(&state.pool)
            .await;
        return None;
    }

    let user = sqlx::query_as::<_, AdminUserRow>(
        "SELECT id, username, password_hash, totp_enabled, totp_secret_enc, recovery_codes_json \
         FROM admin_users WHERE id = ? LIMIT 1",
    )
    .bind(&session.user_id)
    .fetch_optional(&state.pool)
    .await
    .ok()??;

    Some(AuthenticatedAdmin { session, user })
}

#[allow(clippy::result_large_err)]
async fn require_admin(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<AuthenticatedAdmin, Response> {
    let Some(auth) = load_session(state, headers).await else {
        return Err(no_store(Redirect::to("/admin/login").into_response()));
    };
    if auth.session.mfa_verified == 0 {
        return Err(no_store(Redirect::to("/admin/2fa").into_response()));
    }
    Ok(auth)
}

#[allow(clippy::result_large_err)]
fn require_csrf(auth: &AuthenticatedAdmin, provided: Option<&str>) -> Result<(), Response> {
    let ok = provided.is_some_and(|tok| constant_time_str_eq(tok, &auth.session.csrf_token));
    if ok {
        Ok(())
    } else {
        Err(no_store(
            (StatusCode::FORBIDDEN, "Invalid or missing CSRF token.").into_response(),
        ))
    }
}

fn parse_urlencoded_form(bytes: &[u8]) -> HashMap<String, String> {
    url::form_urlencoded::parse(bytes)
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect()
}

fn fold_diacritic_char(ch: char) -> Option<char> {
    if ch.is_ascii_alphanumeric() {
        return Some(ch.to_ascii_lowercase());
    }
    match ch {
        // Vietnamese & common Latin vowels
        'à' | 'á' | 'ả' | 'ã' | 'ạ' | 'ă' | 'ằ' | 'ắ' | 'ẳ' | 'ẵ' | 'ặ' | 'â' | 'ầ' | 'ấ' | 'ẩ'
        | 'ẫ' | 'ậ' | 'ä' | 'å' | 'À' | 'Á' | 'Ả' | 'Ã' | 'Ạ' | 'Ă' | 'Ằ' | 'Ắ' | 'Ẳ' | 'Ẵ'
        | 'Ặ' | 'Â' | 'Ầ' | 'Ấ' | 'Ẩ' | 'Ẫ' | 'Ậ' | 'Ä' | 'Å' => Some('a'),
        'è' | 'é' | 'ẻ' | 'ẽ' | 'ẹ' | 'ê' | 'ề' | 'ế' | 'ể' | 'ễ' | 'ệ' | 'ë' | 'È' | 'É' | 'Ẻ'
        | 'Ẽ' | 'Ẹ' | 'Ê' | 'Ề' | 'Ế' | 'Ể' | 'Ễ' | 'Ệ' | 'Ë' => Some('e'),
        'ì' | 'í' | 'ỉ' | 'ĩ' | 'ị' | 'î' | 'ï' | 'Ì' | 'Í' | 'Ỉ' | 'Ĩ' | 'Ị' | 'Î' | 'Ï' => {
            Some('i')
        }
        'ò' | 'ó' | 'ỏ' | 'õ' | 'ọ' | 'ô' | 'ồ' | 'ố' | 'ổ' | 'ỗ' | 'ộ' | 'ơ' | 'ờ' | 'ớ' | 'ở'
        | 'ỡ' | 'ợ' | 'ö' | 'ø' | 'Ò' | 'Ó' | 'Ỏ' | 'Õ' | 'Ọ' | 'Ô' | 'Ồ' | 'Ố' | 'Ổ' | 'Ỗ'
        | 'Ộ' | 'Ơ' | 'Ờ' | 'Ớ' | 'Ở' | 'Ỡ' | 'Ợ' | 'Ö' | 'Ø' => Some('o'),
        'ù' | 'ú' | 'ủ' | 'ũ' | 'ụ' | 'ư' | 'ừ' | 'ứ' | 'ử' | 'ữ' | 'ự' | 'û' | 'ü' | 'Ù' | 'Ú'
        | 'Ủ' | 'Ũ' | 'Ụ' | 'Ư' | 'Ừ' | 'Ứ' | 'Ử' | 'Ữ' | 'Ự' | 'Û' | 'Ü' => {
            Some('u')
        }
        'ỳ' | 'ý' | 'ỷ' | 'ỹ' | 'ỵ' | 'ÿ' | 'Ỳ' | 'Ý' | 'Ỷ' | 'Ỹ' | 'Ỵ' | 'Ÿ' => {
            Some('y')
        }
        'đ' | 'Đ' => Some('d'),
        'ç' | 'Ç' => Some('c'),
        'ñ' | 'Ñ' => Some('n'),
        _ => None,
    }
}

fn slugify(input: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in input.trim().chars() {
        // Ignore Unicode combining diacritical marks (e.g. NFD Vietnamese input)
        if ('\u{0300}'..='\u{036F}').contains(&ch) {
            continue;
        }
        if let Some(folded) = fold_diacritic_char(ch) {
            out.push(folded);
            last_dash = false;
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
    }
    out.trim_end_matches('-').to_string()
}

fn valid_content_slug(slug: &str, is_page: bool) -> bool {
    is_valid_slug(slug)
        && !(is_page
            && matches!(
                slug,
                "about"
                    | "admin"
                    | "blog"
                    | "books"
                    | "bookmarks"
                    | "tools"
                    | "photos"
                    | "newsletter"
                    | "static"
                    | "media"
                    | "og"
                    | "api"
            ))
}

fn is_valid_slug(slug: &str) -> bool {
    !slug.is_empty()
        && slug.len() <= 120
        && !slug.starts_with('-')
        && !slug.ends_with('-')
        && slug
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

pub fn editor_text_to_blocks(text: &str) -> Vec<ContentBlock> {
    let normalized = text.replace("\r\n", "\n");
    let mut blocks = Vec::new();
    for raw_chunk in normalized.split("\n\n") {
        let chunk = raw_chunk.trim();
        if chunk.is_empty() {
            continue;
        }
        if let Some(h3) = chunk.strip_prefix("### ") {
            blocks.push(ContentBlock::Heading3 {
                id: String::new(),
                text: h3.trim().to_string(),
            });
        } else if let Some(h2) = chunk.strip_prefix("## ") {
            blocks.push(ContentBlock::Heading2 {
                id: String::new(),
                text: h2.trim().to_string(),
            });
        } else if let Some(callout) = chunk.strip_prefix("> ") {
            blocks.push(ContentBlock::Callout {
                id: String::new(),
                emoji: Some("💡".to_string()),
                text: callout.trim().to_string(),
            });
        } else {
            blocks.push(ContentBlock::Paragraph {
                id: String::new(),
                rich_text: vec![RichTextRun {
                    text: chunk.to_string(),
                    href: None,
                    bold: false,
                    italic: false,
                    code: false,
                }],
            });
        }
    }
    blocks
}

pub fn has_structured_blocks(blocks_json: &str) -> bool {
    let Ok(blocks) = serde_json::from_str::<Vec<ContentBlock>>(blocks_json) else {
        // Treat unparseable/custom JSON as structured so plain-text editor never overwrites it.
        return !blocks_json.trim().is_empty() && blocks_json.trim() != "[]";
    };
    blocks.iter().any(|block| match block {
        ContentBlock::Image { .. }
        | ContentBlock::Table { .. }
        | ContentBlock::Video { .. }
        | ContentBlock::Code { .. } => true,
        ContentBlock::Heading2 { id, .. } | ContentBlock::Heading3 { id, .. } => {
            !id.trim().is_empty()
        }
        ContentBlock::Callout { id, emoji, .. } => {
            !id.trim().is_empty() || emoji.as_deref() != Some("💡")
        }
        ContentBlock::Paragraph { id, rich_text } => {
            !id.trim().is_empty()
                || rich_text.len() > 1
                || rich_text
                    .iter()
                    .any(|r| r.href.is_some() || r.bold || r.italic || r.code)
        }
    })
}

pub fn summarize_blocks(blocks_json: &str) -> String {
    let Ok(blocks) = serde_json::from_str::<Vec<ContentBlock>>(blocks_json) else {
        return "custom JSON content".to_string();
    };
    let (mut paragraphs, mut headings, mut images, mut code, mut tables, mut videos, mut callouts) =
        (0usize, 0usize, 0usize, 0usize, 0usize, 0usize, 0usize);
    for block in &blocks {
        match block {
            ContentBlock::Paragraph { .. } => paragraphs += 1,
            ContentBlock::Heading2 { .. } | ContentBlock::Heading3 { .. } => headings += 1,
            ContentBlock::Image { .. } => images += 1,
            ContentBlock::Code { .. } => code += 1,
            ContentBlock::Table { .. } => tables += 1,
            ContentBlock::Video { .. } => videos += 1,
            ContentBlock::Callout { .. } => callouts += 1,
        }
    }
    let mut details = Vec::new();
    if headings > 0 {
        details.push(format!("{headings} heading"));
    }
    if paragraphs > 0 {
        details.push(format!("{paragraphs} paragraph"));
    }
    if images > 0 {
        details.push(format!("{images} image"));
    }
    if code > 0 {
        details.push(format!("{code} code"));
    }
    if tables > 0 {
        details.push(format!("{tables} table"));
    }
    if videos > 0 {
        details.push(format!("{videos} video"));
    }
    if callouts > 0 {
        details.push(format!("{callouts} callout"));
    }
    if details.is_empty() {
        "0 blocks".to_string()
    } else {
        format!("{} blocks ({})", blocks.len(), details.join(", "))
    }
}

pub fn blocks_to_editor_text(blocks_json: &str) -> String {
    let Ok(blocks) = serde_json::from_str::<Vec<ContentBlock>>(blocks_json) else {
        return String::new();
    };
    let mut parts = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Heading2 { text, .. } => parts.push(format!("## {text}")),
            ContentBlock::Heading3 { text, .. } => parts.push(format!("### {text}")),
            ContentBlock::Callout { text, .. } => parts.push(format!("> {text}")),
            ContentBlock::Paragraph { rich_text, .. } => {
                let joined: String = rich_text.into_iter().map(|r| r.text).collect();
                if !joined.trim().is_empty() {
                    parts.push(joined);
                }
            }
            ContentBlock::Code { code, .. } => parts.push(code),
            _ => {}
        }
    }
    parts.join("\n\n")
}

enum RecoveryConsumeResult {
    Consumed,
    InvalidOrUsed,
    DbError(anyhow::Error),
}

async fn consume_recovery_code_and_verify_session(
    pool: &SqlitePool,
    user_id: &str,
    session_hash: &str,
    code: &str,
) -> RecoveryConsumeResult {
    let normalized = normalize_recovery_code(code);
    if normalized.is_empty() {
        return RecoveryConsumeResult::InvalidOrUsed;
    }
    let candidate_hash = sha256_hex(normalized.as_bytes());

    let mut tx = match pool.begin_with("BEGIN IMMEDIATE").await {
        Ok(t) => t,
        Err(err) => return RecoveryConsumeResult::DbError(err.into()),
    };

    let current_json: Option<(String,)> =
        match sqlx::query_as("SELECT recovery_codes_json FROM admin_users WHERE id = ? LIMIT 1")
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await
        {
            Ok(row) => row,
            Err(err) => return RecoveryConsumeResult::DbError(err.into()),
        };

    let Some((raw_json,)) = current_json else {
        return RecoveryConsumeResult::InvalidOrUsed;
    };

    let mut stored_hashes: Vec<String> = serde_json::from_str(&raw_json).unwrap_or_default();
    let Some(idx) = stored_hashes
        .iter()
        .position(|h| constant_time_str_eq(h, &candidate_hash))
    else {
        return RecoveryConsumeResult::InvalidOrUsed;
    };

    stored_hashes.remove(idx);
    let updated_json = serde_json::to_string(&stored_hashes).unwrap_or_else(|_| "[]".into());
    let now = Utc::now().to_rfc3339();

    let user_update = sqlx::query(
        "UPDATE admin_users SET recovery_codes_json = ?, updated_at = ? \
         WHERE id = ? AND recovery_codes_json = ?",
    )
    .bind(&updated_json)
    .bind(&now)
    .bind(user_id)
    .bind(&raw_json)
    .execute(&mut *tx)
    .await;

    match user_update {
        Ok(res) if res.rows_affected() == 1 => {}
        Ok(_) => {
            let _ = tx.rollback().await;
            return RecoveryConsumeResult::InvalidOrUsed;
        }
        Err(err) => {
            let _ = tx.rollback().await;
            return RecoveryConsumeResult::DbError(err.into());
        }
    }

    let session_update = sqlx::query(
        "UPDATE admin_sessions SET mfa_verified = 1 WHERE session_hash = ? AND mfa_verified = 0",
    )
    .bind(session_hash)
    .execute(&mut *tx)
    .await;

    match session_update {
        Ok(res) if res.rows_affected() == 1 => {}
        Ok(_) => {
            let _ = tx.rollback().await;
            return RecoveryConsumeResult::DbError(anyhow!(
                "Admin session could not be upgraded to MFA-verified"
            ));
        }
        Err(err) => {
            let _ = tx.rollback().await;
            return RecoveryConsumeResult::DbError(err.into());
        }
    }

    if let Err(err) = tx.commit().await {
        return RecoveryConsumeResult::DbError(err.into());
    }

    RecoveryConsumeResult::Consumed
}

// ============================================================================
// HTTP Handlers
// ============================================================================

pub async fn admin_login_get(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Some(auth) = load_session(&state, &headers).await {
        if auth.session.mfa_verified == 1 {
            return no_store(Redirect::to("/admin").into_response());
        }
        return no_store(Redirect::to("/admin/2fa").into_response());
    }

    let title = state.profile.page_title("Admin Sign In");
    let mut ctx = admin_context(&state, "/admin/login", &title);
    ctx.insert("error", "");
    ctx.insert("username", "");
    render_admin_template(&state, "admin_login.html", &ctx, StatusCode::OK)
}

pub async fn admin_login_post(State(state): State<Arc<AppState>>, req: Request<Body>) -> Response {
    let peer_ip = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0.ip());
    let client_ip = resolve_client_ip(peer_ip, req.headers(), &state.config.trusted_proxy_cidrs);

    if !state
        .rate_limiter
        .allow("admin-login", &client_ip, LOGIN_LIMIT, LOGIN_WINDOW)
    {
        let title = state.profile.page_title("Admin Sign In");
        let mut ctx = admin_context(&state, "/admin/login", &title);
        ctx.insert(
            "error",
            "Too many sign-in attempts. Please wait 15 minutes.",
        );
        ctx.insert("username", "");
        return render_admin_template(
            &state,
            "admin_login.html",
            &ctx,
            StatusCode::TOO_MANY_REQUESTS,
        );
    }

    let Ok(body) = axum::body::to_bytes(req.into_body(), 8_192).await else {
        return no_store(StatusCode::PAYLOAD_TOO_LARGE.into_response());
    };
    let form = parse_urlencoded_form(&body);
    let username = form.get("username").map(|s| s.trim()).unwrap_or("");
    let password = form.get("password").map(|s| s.as_str()).unwrap_or("");

    let user = sqlx::query_as::<_, AdminUserRow>(
        "SELECT id, username, password_hash, totp_enabled, totp_secret_enc, recovery_codes_json \
         FROM admin_users WHERE username = ? LIMIT 1",
    )
    .bind(username)
    .fetch_optional(&state.pool)
    .await
    .ok()
    .flatten();

    let valid = user
        .as_ref()
        .is_some_and(|u| verify_password(password, &u.password_hash));

    let Some(user) = user.filter(|_| valid) else {
        let title = state.profile.page_title("Admin Sign In");
        let mut ctx = admin_context(&state, "/admin/login", &title);
        ctx.insert("error", "Invalid username or password.");
        ctx.insert("username", username);
        return render_admin_template(&state, "admin_login.html", &ctx, StatusCode::UNAUTHORIZED);
    };

    let requires_mfa = user.totp_enabled == 1;
    let Ok((raw_token, _session)) = create_session(&state.pool, &user.id, !requires_mfa).await
    else {
        return no_store(render_error_page(&state, StatusCode::INTERNAL_SERVER_ERROR));
    };

    let target = if requires_mfa { "/admin/2fa" } else { "/admin" };
    let cookie = build_session_cookie(
        &raw_token,
        state.config.is_https(),
        SESSION_TTL_HOURS * 3600,
    );
    let mut res = Redirect::to(target).into_response();
    if let Ok(val) = HeaderValue::from_str(&cookie) {
        res.headers_mut().insert(header::SET_COOKIE, val);
    }
    no_store(res)
}

pub async fn admin_2fa_get(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let Some(auth) = load_session(&state, &headers).await else {
        return no_store(Redirect::to("/admin/login").into_response());
    };
    if auth.session.mfa_verified == 1 {
        return no_store(Redirect::to("/admin").into_response());
    }

    let title = state.profile.page_title("Two-Factor Verification");
    let mut ctx = admin_context(&state, "/admin/2fa", &title);
    ctx.insert("csrf_token", &auth.session.csrf_token);
    ctx.insert("username", &auth.user.username);
    ctx.insert("error", "");
    render_admin_template(&state, "admin_2fa.html", &ctx, StatusCode::OK)
}

pub async fn admin_2fa_post(State(state): State<Arc<AppState>>, req: Request<Body>) -> Response {
    let peer_ip = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0.ip());
    let client_ip = resolve_client_ip(peer_ip, req.headers(), &state.config.trusted_proxy_cidrs);

    let Some(auth) = load_session(&state, req.headers()).await else {
        return no_store(Redirect::to("/admin/login").into_response());
    };
    if auth.session.mfa_verified == 1 {
        return no_store(Redirect::to("/admin").into_response());
    }

    if !state
        .rate_limiter
        .allow("admin-2fa", &client_ip, TOTP_LIMIT, TOTP_WINDOW)
    {
        let title = state.profile.page_title("Two-Factor Verification");
        let mut ctx = admin_context(&state, "/admin/2fa", &title);
        ctx.insert("csrf_token", &auth.session.csrf_token);
        ctx.insert("username", &auth.user.username);
        ctx.insert(
            "error",
            "Too many verification attempts. Please try again later.",
        );
        return render_admin_template(
            &state,
            "admin_2fa.html",
            &ctx,
            StatusCode::TOO_MANY_REQUESTS,
        );
    }

    let Ok(body) = axum::body::to_bytes(req.into_body(), 8_192).await else {
        return no_store(StatusCode::PAYLOAD_TOO_LARGE.into_response());
    };
    let form = parse_urlencoded_form(&body);
    if let Err(resp) = require_csrf(&auth, form.get("csrf_token").map(|s| s.as_str())) {
        return resp;
    }

    let code = form.get("code").map(|s| s.trim()).unwrap_or("");

    // 1. Try 6-digit TOTP code
    if let (Some(key), Some(enc)) = (&state.config.admin_totp_key, &auth.user.totp_secret_enc)
        && let Ok(secret_bytes) = decrypt_totp_secret(key, enc)
        && verify_totp_code(&secret_bytes, code)
    {
        match sqlx::query(
            "UPDATE admin_sessions SET mfa_verified = 1 WHERE session_hash = ? AND mfa_verified = 0",
        )
        .bind(&auth.session.session_hash)
        .execute(&state.pool)
        .await
        {
            Ok(res) if res.rows_affected() == 1 => {
                return no_store(Redirect::to("/admin").into_response());
            }
            Ok(_) => {
                tracing::error!("Admin session missing or already upgraded during TOTP verify");
                return no_store(render_error_page(&state, StatusCode::INTERNAL_SERVER_ERROR));
            }
            Err(err) => {
                tracing::error!(error = %err, "Failed persisting MFA session upgrade after TOTP");
                return no_store(render_error_page(&state, StatusCode::INTERNAL_SERVER_ERROR));
            }
        }
    }

    // 2. Fallback: atomic one-time recovery code consumption + session MFA upgrade in one transaction
    if !code.is_empty() {
        match consume_recovery_code_and_verify_session(
            &state.pool,
            &auth.user.id,
            &auth.session.session_hash,
            code,
        )
        .await
        {
            RecoveryConsumeResult::Consumed => {
                return no_store(Redirect::to("/admin").into_response());
            }
            RecoveryConsumeResult::InvalidOrUsed => {}
            RecoveryConsumeResult::DbError(err) => {
                tracing::error!(error = %err, "DB failure while verifying recovery code");
                return no_store(render_error_page(&state, StatusCode::INTERNAL_SERVER_ERROR));
            }
        }
    }

    let title = state.profile.page_title("Two-Factor Verification");
    let mut ctx = admin_context(&state, "/admin/2fa", &title);
    ctx.insert("csrf_token", &auth.session.csrf_token);
    ctx.insert("username", &auth.user.username);
    ctx.insert("error", "Invalid authentication code or recovery code.");
    render_admin_template(&state, "admin_2fa.html", &ctx, StatusCode::UNAUTHORIZED)
}

pub async fn admin_logout_post(State(state): State<Arc<AppState>>, req: Request<Body>) -> Response {
    let Some(auth) = load_session(&state, req.headers()).await else {
        return no_store(Redirect::to("/admin/login").into_response());
    };
    let Ok(body) = axum::body::to_bytes(req.into_body(), 4_096).await else {
        return no_store(StatusCode::PAYLOAD_TOO_LARGE.into_response());
    };
    let form = parse_urlencoded_form(&body);
    if let Err(resp) = require_csrf(&auth, form.get("csrf_token").map(|s| s.as_str())) {
        return resp;
    }

    let _ = sqlx::query("DELETE FROM admin_sessions WHERE session_hash = ?")
        .bind(&auth.session.session_hash)
        .execute(&state.pool)
        .await;

    let clear_cookie = build_session_cookie("", state.config.is_https(), 0);
    let mut res = Redirect::to("/admin/login").into_response();
    if let Ok(val) = HeaderValue::from_str(&clear_cookie) {
        res.headers_mut().insert(header::SET_COOKIE, val);
    }
    no_store(res)
}

pub async fn admin_dashboard_get(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let auth = match require_admin(&state, &headers).await {
        Ok(a) => a,
        Err(resp) => return resp,
    };

    let rows: Vec<ContentRow> = match sqlx::query_as(
        r#"
        SELECT
            c.id, c.kind, c.slug, c.title, c.description, c.status,
            c.published_at, c.modified_at, c.is_featured, c.show_navigation,
            cm.sha256 AS cover_media_sha256, cm.width AS cover_media_width, cm.height AS cover_media_height,
            c.cover_video_url, c.cover_icon, sm.sha256 AS social_media_sha256,
            c.source_id, c.body_blocks_json, c.body_html
        FROM contents c
        LEFT JOIN media_assets cm ON cm.id = c.cover_media_id
        LEFT JOIN media_assets sm ON sm.id = c.social_media_id
        ORDER BY (c.status = 'draft') DESC, COALESCE(c.modified_at, c.published_at, '') DESC, c.slug ASC
        "#,
    )
    .fetch_all(&state.pool)
    .await
    {
        Ok(r) => r,
        Err(err) => {
            tracing::error!(error = %err, "Failed listing admin contents");
            return no_store(render_error_page(&state, StatusCode::INTERNAL_SERVER_ERROR));
        }
    };

    let items: Vec<AdminPostListItem> = rows
        .into_iter()
        .map(|r| {
            let preview_url = if r.kind == "post" {
                format!("/admin/preview/blog/{}", r.slug)
            } else {
                format!("/admin/pages/{}/preview", r.id)
            };
            let public_url = if r.status == "published" {
                if r.kind == "post" {
                    format!("/blog/{}", r.slug)
                } else {
                    format!("/{}", r.slug)
                }
            } else {
                String::new()
            };
            let updated_label = r
                .modified_at
                .as_deref()
                .or(r.published_at.as_deref())
                .unwrap_or("")
                .chars()
                .take(10)
                .collect::<String>();
            AdminPostListItem {
                edit_url: format!("/admin/posts/{}", r.id),
                preview_url,
                public_url,
                updated_label,
                id: r.id,
                kind: r.kind,
                slug: r.slug,
                title: r.title,
                status: r.status,
                published_at: r.published_at.unwrap_or_default(),
                modified_at: r.modified_at.unwrap_or_default(),
            }
        })
        .collect();

    let draft_count = items.iter().filter(|i| i.status == "draft").count();
    let post_count = items.iter().filter(|i| i.kind == "post").count();
    let page_count = items.iter().filter(|i| i.kind == "page").count();

    let suggestion_count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM book_suggestions")
        .fetch_one(&state.pool)
        .await
        .unwrap_or((0,));
    let books_count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM books")
        .fetch_one(&state.pool)
        .await
        .unwrap_or((0,));
    let bookmarks_count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM bookmarks")
        .fetch_one(&state.pool)
        .await
        .unwrap_or((0,));
    let tools_count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM tools")
        .fetch_one(&state.pool)
        .await
        .unwrap_or((0,));
    let photos_count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM photos")
        .fetch_one(&state.pool)
        .await
        .unwrap_or((0,));

    let title = state.profile.page_title("Admin");
    let mut ctx = admin_context(&state, "/admin", &title);
    ctx.insert("username", &auth.user.username);
    ctx.insert("csrf_token", &auth.session.csrf_token);
    ctx.insert("totp_enabled", &(auth.user.totp_enabled == 1));
    ctx.insert("items", &items);
    ctx.insert("draft_count", &draft_count);
    ctx.insert("post_count", &post_count);
    ctx.insert("page_count", &page_count);
    ctx.insert("suggestion_count", &suggestion_count.0);
    ctx.insert("books_count", &books_count.0);
    ctx.insert("bookmarks_count", &bookmarks_count.0);
    ctx.insert("tools_count", &tools_count.0);
    ctx.insert("photos_count", &photos_count.0);
    render_admin_template(&state, "admin_dashboard.html", &ctx, StatusCode::OK)
}

pub async fn admin_post_new_get(
    State(state): State<Arc<AppState>>,
    axum::extract::OriginalUri(uri): axum::extract::OriginalUri,
    headers: HeaderMap,
) -> Response {
    let auth = match require_admin(&state, &headers).await {
        Ok(a) => a,
        Err(resp) => return resp,
    };

    let path = uri.path();
    let is_page = path == "/admin/pages/new";
    let mut ctx = admin_context(
        &state,
        path,
        if is_page {
            "New Page – Admin"
        } else {
            "New Post – Admin"
        },
    );
    ctx.insert("is_page", &is_page);
    ctx.insert("username", &auth.user.username);
    ctx.insert("csrf_token", &auth.session.csrf_token);
    ctx.insert("is_new", &true);
    ctx.insert("post_id", "");
    ctx.insert("title", "");
    ctx.insert("slug", "");
    ctx.insert("description", "");
    ctx.insert("status", "draft");
    ctx.insert("body_text", "");
    ctx.insert("is_structured_body", &false);
    ctx.insert("structured_summary", "");
    ctx.insert("body_blocks_json", "");
    ctx.insert("cover_media_sha256", "");
    ctx.insert("preview_url", "");
    ctx.insert("error", "");
    ctx.insert("notice", "");
    render_admin_template(&state, "admin_post_form.html", &ctx, StatusCode::OK)
}

pub async fn admin_post_new_post(
    State(state): State<Arc<AppState>>,
    req: Request<Body>,
) -> Response {
    let auth = match require_admin(&state, req.headers()).await {
        Ok(a) => a,
        Err(resp) => return resp,
    };
    let is_page = req.uri().path() == "/admin/pages/new";
    let path = if is_page {
        "/admin/pages/new"
    } else {
        "/admin/posts/new"
    };
    let Ok(body) = axum::body::to_bytes(req.into_body(), 256 * 1024).await else {
        return no_store(StatusCode::PAYLOAD_TOO_LARGE.into_response());
    };
    let form = parse_urlencoded_form(&body);
    if let Err(resp) = require_csrf(&auth, form.get("csrf_token").map(|s| s.as_str())) {
        return resp;
    }

    let title = form.get("title").map(|s| s.trim()).unwrap_or("");
    let raw_slug = form.get("slug").map(|s| s.trim()).unwrap_or("");
    let slug = if raw_slug.is_empty() {
        slugify(title)
    } else {
        slugify(raw_slug)
    };
    let description = form.get("description").map(|s| s.trim()).unwrap_or("");
    let status = match form.get("status").map(|s| s.as_str()) {
        Some("published") => "published",
        _ => "draft",
    };
    let body_text = form.get("body_text").map(|s| s.as_str()).unwrap_or("");

    if title.is_empty() || !valid_content_slug(&slug, is_page) {
        let mut ctx = admin_context(
            &state,
            path,
            if is_page {
                "New Page – Admin"
            } else {
                "New Post – Admin"
            },
        );
        ctx.insert("is_page", &is_page);
        ctx.insert("username", &auth.user.username);
        ctx.insert("csrf_token", &auth.session.csrf_token);
        ctx.insert("is_new", &true);
        ctx.insert("post_id", "");
        ctx.insert("title", title);
        ctx.insert("slug", &slug);
        ctx.insert("description", description);
        ctx.insert("status", status);
        ctx.insert("body_text", body_text);
        ctx.insert("is_structured_body", &false);
        ctx.insert("structured_summary", "");
        ctx.insert("body_blocks_json", "");
        ctx.insert("cover_media_sha256", "");
        ctx.insert("preview_url", "");
        ctx.insert(
            "error",
            "Enter a title and an available slug. Built-in page addresses are reserved.",
        );
        ctx.insert("notice", "");
        return render_admin_template(
            &state,
            "admin_post_form.html",
            &ctx,
            StatusCode::BAD_REQUEST,
        );
    }

    let blocks = editor_text_to_blocks(body_text);
    let blocks_json = serde_json::to_string(&blocks).unwrap_or_else(|_| "[]".to_string());
    let body_html = render_blocks_html(&blocks, &HashMap::new());
    let id = Uuid::new_v4().to_string();
    let now = Utc::now().to_rfc3339();
    let published_at = if status == "published" {
        Some(now.clone())
    } else {
        None
    };

    let res = sqlx::query(
        r#"
        INSERT INTO contents (
            id, kind, slug, title, description, status, published_at, modified_at,
            is_featured, show_navigation, body_blocks_json, body_html
        )
        VALUES (?, ?, ?, ?, ?, ?, ?, ?, 0, 0, ?, ?)
        "#,
    )
    .bind(&id)
    .bind(if is_page { "page" } else { "post" })
    .bind(&slug)
    .bind(title)
    .bind(if description.is_empty() {
        None
    } else {
        Some(description)
    })
    .bind(status)
    .bind(&published_at)
    .bind(&now)
    .bind(&blocks_json)
    .bind(&body_html)
    .execute(&state.pool)
    .await;

    if let Err(err) = res {
        let mut ctx = admin_context(
            &state,
            path,
            if is_page {
                "New Page – Admin"
            } else {
                "New Post – Admin"
            },
        );
        ctx.insert("is_page", &is_page);
        ctx.insert("username", &auth.user.username);
        ctx.insert("csrf_token", &auth.session.csrf_token);
        ctx.insert("is_new", &true);
        ctx.insert("post_id", "");
        ctx.insert("title", title);
        ctx.insert("slug", &slug);
        ctx.insert("description", description);
        ctx.insert("status", status);
        ctx.insert("body_text", body_text);
        ctx.insert("is_structured_body", &false);
        ctx.insert("structured_summary", "");
        ctx.insert("body_blocks_json", "");
        ctx.insert("cover_media_sha256", "");
        ctx.insert("preview_url", "");
        ctx.insert(
            "error",
            &format!("Could not save post (duplicate slug?): {err}"),
        );
        ctx.insert("notice", "");
        return render_admin_template(&state, "admin_post_form.html", &ctx, StatusCode::CONFLICT);
    }

    if !is_page && status == "published" {
        let _ = refresh_rss_cache(&state).await;
        clear_og_cache_dir(&state.config.og_cache_dir);
    }

    no_store(Redirect::to(&format!("/admin/posts/{id}")).into_response())
}

async fn fetch_content_by_id(pool: &SqlitePool, id: &str) -> anyhow::Result<Option<ContentRow>> {
    let row = sqlx::query_as::<_, ContentRow>(
        r#"
        SELECT
            c.id, c.kind, c.slug, c.title, c.description, c.status,
            c.published_at, c.modified_at, c.is_featured, c.show_navigation,
            cm.sha256 AS cover_media_sha256, cm.width AS cover_media_width, cm.height AS cover_media_height,
            c.cover_video_url, c.cover_icon, sm.sha256 AS social_media_sha256,
            c.source_id, c.body_blocks_json, c.body_html
        FROM contents c
        LEFT JOIN media_assets cm ON cm.id = c.cover_media_id
        LEFT JOIN media_assets sm ON sm.id = c.social_media_id
        WHERE c.id = ? LIMIT 1
        "#,
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

struct EditFormDraft<'a> {
    title: &'a str,
    slug: &'a str,
    description: &'a str,
    status: &'a str,
    body_text: Option<&'a str>,
    expected_modified_at: &'a str,
}

fn render_edit_form(
    state: &AppState,
    auth: &AuthenticatedAdmin,
    post: &ContentRow,
    error: &str,
    notice: &str,
    status: StatusCode,
) -> Response {
    render_edit_form_with_draft(state, auth, post, None, error, notice, status)
}

fn render_edit_form_with_draft(
    state: &AppState,
    auth: &AuthenticatedAdmin,
    post: &ContentRow,
    draft: Option<EditFormDraft<'_>>,
    error: &str,
    notice: &str,
    status: StatusCode,
) -> Response {
    let form_title = draft.as_ref().map(|d| d.title).unwrap_or(&post.title);
    let form_slug = draft.as_ref().map(|d| d.slug).unwrap_or(&post.slug);
    let form_description = draft
        .as_ref()
        .map(|d| d.description)
        .unwrap_or(post.description.as_deref().unwrap_or(""));
    let form_status = draft.as_ref().map(|d| d.status).unwrap_or(&post.status);
    let expected_modified_at = draft
        .as_ref()
        .map(|d| d.expected_modified_at)
        .unwrap_or(post.modified_at.as_deref().unwrap_or(""));

    let mut ctx = admin_context(
        state,
        &format!("/admin/posts/{}", post.id),
        &format!("Edit {} – Admin", post.title),
    );
    ctx.insert("username", &auth.user.username);
    ctx.insert("csrf_token", &auth.session.csrf_token);
    ctx.insert("is_page", &(post.kind == "page"));
    ctx.insert("is_new", &false);
    ctx.insert("post_id", &post.id);
    ctx.insert("expected_modified_at", expected_modified_at);
    ctx.insert("title", form_title);
    ctx.insert("slug", form_slug);
    ctx.insert("description", form_description);
    ctx.insert("status", form_status);
    let is_structured = has_structured_blocks(&post.body_blocks_json);
    ctx.insert("is_structured_body", &is_structured);
    ctx.insert(
        "structured_summary",
        &if is_structured {
            summarize_blocks(&post.body_blocks_json)
        } else {
            String::new()
        },
    );
    ctx.insert("body_blocks_json", &post.body_blocks_json);
    let form_body_text = if is_structured {
        String::new()
    } else if let Some(submitted) = draft.as_ref().and_then(|d| d.body_text) {
        submitted.to_string()
    } else {
        blocks_to_editor_text(&post.body_blocks_json)
    };
    ctx.insert("body_text", &form_body_text);
    ctx.insert(
        "cover_media_sha256",
        post.cover_media_sha256.as_deref().unwrap_or(""),
    );
    let preview_url = if post.kind == "post" {
        format!("/admin/preview/blog/{}", post.slug)
    } else {
        format!("/admin/pages/{}/preview", post.id)
    };
    ctx.insert("preview_url", &preview_url);
    ctx.insert("error", error);
    ctx.insert("notice", notice);
    render_admin_template(state, "admin_post_form.html", &ctx, status)
}

pub async fn admin_post_edit_get(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let auth = match require_admin(&state, &headers).await {
        Ok(a) => a,
        Err(resp) => return resp,
    };

    let post = match fetch_content_by_id(&state.pool, &id).await {
        Ok(Some(row)) => row,
        Ok(None) => return no_store(render_not_found(&state)),
        Err(_) => return no_store(render_error_page(&state, StatusCode::INTERNAL_SERVER_ERROR)),
    };

    render_edit_form(&state, &auth, &post, "", "", StatusCode::OK)
}

pub async fn admin_post_edit_post(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let auth = match require_admin(&state, req.headers()).await {
        Ok(a) => a,
        Err(resp) => return resp,
    };

    let existing = match fetch_content_by_id(&state.pool, &id).await {
        Ok(Some(row)) => row,
        Ok(None) => return no_store(render_not_found(&state)),
        Err(_) => return no_store(render_error_page(&state, StatusCode::INTERNAL_SERVER_ERROR)),
    };

    let Ok(body) = axum::body::to_bytes(req.into_body(), 256 * 1024).await else {
        return no_store(StatusCode::PAYLOAD_TOO_LARGE.into_response());
    };
    let form = parse_urlencoded_form(&body);
    if let Err(resp) = require_csrf(&auth, form.get("csrf_token").map(|s| s.as_str())) {
        return resp;
    }

    let title = form.get("title").map(|s| s.trim()).unwrap_or("");
    let raw_slug = form.get("slug").map(|s| s.trim()).unwrap_or("");
    let slug = if raw_slug.is_empty() {
        slugify(title)
    } else {
        slugify(raw_slug)
    };
    let description = form.get("description").map(|s| s.trim()).unwrap_or("");
    let status = match form.get("status").map(|s| s.as_str()) {
        Some("published") => "published",
        _ => "draft",
    };
    let submitted_body = form.get("body_text").map(|s| s.as_str());
    let expected_modified_at = form.get("expected_modified_at").map(|s| s.as_str());
    let retry_expected_modified_at =
        expected_modified_at.unwrap_or(existing.modified_at.as_deref().unwrap_or(""));

    if title.is_empty() || !valid_content_slug(&slug, existing.kind == "page") {
        let kept_slug = if raw_slug.is_empty() { &slug } else { raw_slug };
        return render_edit_form_with_draft(
            &state,
            &auth,
            &existing,
            Some(EditFormDraft {
                title,
                slug: kept_slug,
                description,
                status,
                body_text: submitted_body,
                expected_modified_at: retry_expected_modified_at,
            }),
            "Enter a title and an available slug. Built-in page addresses are reserved.",
            "",
            StatusCode::BAD_REQUEST,
        );
    }

    // Preserve structured content (images, tables, videos, code blocks, links, heading UUID anchors)
    // unless editing a plain-text post whose body actually changed.
    let existing_is_structured = has_structured_blocks(&existing.body_blocks_json);
    let body_mode = form.get("body_mode").map(|s| s.as_str());
    let (blocks_json, body_html) = if existing_is_structured || body_mode == Some("preserve") {
        (
            existing.body_blocks_json.clone(),
            existing.body_html.clone(),
        )
    } else if let Some(body_text) = submitted_body {
        let normalized_new = body_text.replace("\r\n", "\n");
        let existing_plain = blocks_to_editor_text(&existing.body_blocks_json);
        if normalized_new.trim() == existing_plain.trim() {
            (
                existing.body_blocks_json.clone(),
                existing.body_html.clone(),
            )
        } else {
            let blocks = editor_text_to_blocks(&normalized_new);
            let json = serde_json::to_string(&blocks).unwrap_or_else(|_| "[]".to_string());
            let html = render_blocks_html(&blocks, &HashMap::new());
            (json, html)
        }
    } else {
        (
            existing.body_blocks_json.clone(),
            existing.body_html.clone(),
        )
    };
    let now = Utc::now().to_rfc3339();
    let published_at = if status == "published" {
        existing.published_at.clone().or_else(|| Some(now.clone()))
    } else {
        existing.published_at.clone()
    };

    let update_res = if let Some(expected) = expected_modified_at {
        sqlx::query(
            r#"
            UPDATE contents
            SET title = ?, slug = ?, description = ?, status = ?, published_at = ?, modified_at = ?,
                body_blocks_json = ?, body_html = ?
            WHERE id = ? AND COALESCE(modified_at, '') = ?
            "#,
        )
        .bind(title)
        .bind(&slug)
        .bind(if description.is_empty() {
            None
        } else {
            Some(description)
        })
        .bind(status)
        .bind(&published_at)
        .bind(&now)
        .bind(&blocks_json)
        .bind(&body_html)
        .bind(&id)
        .bind(expected)
        .execute(&state.pool)
        .await
    } else {
        sqlx::query(
            r#"
            UPDATE contents
            SET title = ?, slug = ?, description = ?, status = ?, published_at = ?, modified_at = ?,
                body_blocks_json = ?, body_html = ?
            WHERE id = ?
            "#,
        )
        .bind(title)
        .bind(&slug)
        .bind(if description.is_empty() {
            None
        } else {
            Some(description)
        })
        .bind(status)
        .bind(&published_at)
        .bind(&now)
        .bind(&blocks_json)
        .bind(&body_html)
        .bind(&id)
        .execute(&state.pool)
        .await
    };

    match update_res {
        Err(err) => {
            return render_edit_form_with_draft(
                &state,
                &auth,
                &existing,
                Some(EditFormDraft {
                    title,
                    slug: &slug,
                    description,
                    status,
                    body_text: submitted_body,
                    expected_modified_at: retry_expected_modified_at,
                }),
                &format!("Failed updating post (duplicate slug?): {err}"),
                "",
                StatusCode::CONFLICT,
            );
        }
        Ok(res) if res.rows_affected() == 0 => {
            return render_edit_form_with_draft(
                &state,
                &auth,
                &existing,
                Some(EditFormDraft {
                    title,
                    slug: &slug,
                    description,
                    status,
                    body_text: submitted_body,
                    expected_modified_at: retry_expected_modified_at,
                }),
                "This post was modified in another tab or session since you opened it. Your edits are kept below—reload the latest version in a new tab before saving again.",
                "",
                StatusCode::CONFLICT,
            );
        }
        Ok(_) => {}
    }

    // Refresh derived RSS + OG caches whenever published state changes or a published post is edited
    if existing.kind == "post" && (status == "published" || existing.status == "published") {
        let _ = refresh_rss_cache(&state).await;
        clear_og_cache_dir(&state.config.og_cache_dir);
    }

    let updated = fetch_content_by_id(&state.pool, &id)
        .await
        .ok()
        .flatten()
        .unwrap_or(existing);

    render_edit_form(
        &state,
        &auth,
        &updated,
        "",
        if updated.kind == "page" && status == "published" {
            "Page published."
        } else if status == "published" {
            "Saved and published. RSS and OG caches refreshed."
        } else {
            "Draft saved."
        },
        StatusCode::OK,
    )
}

pub async fn admin_post_cover_upload(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    mut multipart: Multipart,
) -> Response {
    let auth = match require_admin(&state, &headers).await {
        Ok(a) => a,
        Err(resp) => return resp,
    };

    let existing = match fetch_content_by_id(&state.pool, &id).await {
        Ok(Some(row)) => row,
        Ok(None) => return no_store(render_not_found(&state)),
        Err(_) => return no_store(render_error_page(&state, StatusCode::INTERNAL_SERVER_ERROR)),
    };

    let mut csrf_token: Option<String> = None;
    let mut file_bytes: Option<Vec<u8>> = None;
    let mut alt_text: Option<String> = None;

    while let Ok(Some(field)) = multipart.next_field().await {
        let name = field.name().unwrap_or("").to_string();
        match name.as_str() {
            "csrf_token" => {
                if let Ok(text) = field.text().await {
                    csrf_token = Some(text);
                }
            }
            "alt_text" => {
                if let Ok(text) = field.text().await {
                    alt_text = Some(text);
                }
            }
            "cover" => {
                let mut buf = Vec::new();
                let mut field_stream = field;
                let mut too_large = false;
                while let Ok(Some(chunk)) = field_stream.chunk().await {
                    if buf.len() + chunk.len() > MAX_UPLOAD_BYTES {
                        too_large = true;
                        break;
                    }
                    buf.extend_from_slice(&chunk);
                }
                if too_large {
                    return render_edit_form(
                        &state,
                        &auth,
                        &existing,
                        "Uploaded image exceeds 10 MiB limit.",
                        "",
                        StatusCode::PAYLOAD_TOO_LARGE,
                    );
                }
                file_bytes = Some(buf);
            }
            _ => {}
        }
    }

    if let Err(resp) = require_csrf(&auth, csrf_token.as_deref()) {
        return resp;
    }

    let Some(raw) = file_bytes.filter(|b| !b.is_empty()) else {
        return render_edit_form(
            &state,
            &auth,
            &existing,
            "Please select a valid image file.",
            "",
            StatusCode::BAD_REQUEST,
        );
    };

    let stored = match process_and_store_upload(
        &state.media_pipeline,
        &state.pool,
        &state.config.media_dir,
        raw,
        alt_text.as_deref(),
    )
    .await
    {
        Ok(m) => m,
        Err(err) => {
            return render_edit_form(
                &state,
                &auth,
                &existing,
                &format!("Image rejected: {err}"),
                "",
                StatusCode::BAD_REQUEST,
            );
        }
    };

    let now = Utc::now().to_rfc3339();
    if let Err(err) =
        sqlx::query("UPDATE contents SET cover_media_id = ?, modified_at = ? WHERE id = ?")
            .bind(&stored.id)
            .bind(&now)
            .bind(&id)
            .execute(&state.pool)
            .await
    {
        return render_edit_form(
            &state,
            &auth,
            &existing,
            &format!("Failed attaching cover media: {err}"),
            "",
            StatusCode::INTERNAL_SERVER_ERROR,
        );
    }

    if existing.status == "published" {
        clear_og_cache_dir(&state.config.og_cache_dir);
    }

    let updated = fetch_content_by_id(&state.pool, &id)
        .await
        .ok()
        .flatten()
        .unwrap_or(existing);

    render_edit_form(
        &state,
        &auth,
        &updated,
        "",
        &format!(
            "Cover uploaded ({}×{}, {}).",
            stored.width, stored.height, stored.mime_type
        ),
        StatusCode::OK,
    )
}

pub async fn admin_preview_blog_get(
    State(state): State<Arc<AppState>>,
    Path(slug): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_admin(&state, &headers).await {
        return resp;
    }

    let post = match sqlx::query_as::<_, ContentRow>(
        r#"
        SELECT
            c.id, c.kind, c.slug, c.title, c.description, c.status,
            c.published_at, c.modified_at, c.is_featured, c.show_navigation,
            cm.sha256 AS cover_media_sha256, cm.width AS cover_media_width, cm.height AS cover_media_height,
            c.cover_video_url, c.cover_icon, sm.sha256 AS social_media_sha256,
            c.source_id, c.body_blocks_json, c.body_html
        FROM contents c
        LEFT JOIN media_assets cm ON cm.id = c.cover_media_id
        LEFT JOIN media_assets sm ON sm.id = c.social_media_id
        WHERE c.kind = 'post' AND c.slug = ? LIMIT 1
        "#,
    )
    .bind(&slug)
    .fetch_optional(&state.pool)
    .await
    {
        Ok(Some(row)) => row,
        Ok(None) => return no_store(render_not_found(&state)),
        Err(_) => return no_store(render_error_page(&state, StatusCode::INTERNAL_SERVER_ERROR)),
    };

    no_store(render_blog_post_response(&state, &post, true).await)
}

pub async fn admin_suggestions_get(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let auth = match require_admin(&state, &headers).await {
        Ok(a) => a,
        Err(resp) => return resp,
    };

    let suggestions = sqlx::query_as::<_, BookSuggestionRow>(
        "SELECT id, title, author, message, created_at FROM book_suggestions ORDER BY created_at DESC LIMIT 200",
    )
    .fetch_all(&state.pool)
    .await
    .unwrap_or_default();

    let mut ctx = admin_context(&state, "/admin/suggestions", "Book Suggestions – Admin");
    ctx.insert("username", &auth.user.username);
    ctx.insert("csrf_token", &auth.session.csrf_token);
    ctx.insert("suggestions", &suggestions);
    render_admin_template(&state, "admin_suggestions.html", &ctx, StatusCode::OK)
}

pub async fn admin_security_get(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let auth = match require_admin(&state, &headers).await {
        Ok(a) => a,
        Err(resp) => return resp,
    };

    let key_configured = state.config.admin_totp_key.is_some();
    let pending_secret = if auth.user.totp_enabled == 0 && key_configured {
        generate_totp_secret_base32()
    } else {
        String::new()
    };
    let otpauth_uri = if !pending_secret.is_empty() {
        format!(
            "otpauth://totp/{}:{}?secret={}&issuer={}",
            state.config.site_host_display(),
            auth.user.username,
            pending_secret,
            state.config.site_host_display()
        )
    } else {
        String::new()
    };
    let remaining_recovery_codes: usize =
        serde_json::from_str::<Vec<String>>(&auth.user.recovery_codes_json)
            .map(|v| v.len())
            .unwrap_or(0);

    let mut ctx = admin_context(&state, "/admin/security", "Security & 2FA – Admin");
    ctx.insert("username", &auth.user.username);
    ctx.insert("csrf_token", &auth.session.csrf_token);
    ctx.insert("totp_enabled", &(auth.user.totp_enabled == 1));
    ctx.insert("key_configured", &key_configured);
    ctx.insert("pending_secret", &pending_secret);
    ctx.insert("otpauth_uri", &otpauth_uri);
    ctx.insert("remaining_recovery_codes", &remaining_recovery_codes);
    ctx.insert("new_recovery_codes", &Vec::<String>::new());
    ctx.insert("error", "");
    ctx.insert("notice", "");
    render_admin_template(&state, "admin_security.html", &ctx, StatusCode::OK)
}

pub async fn admin_security_enable_2fa_post(
    State(state): State<Arc<AppState>>,
    req: Request<Body>,
) -> Response {
    let auth = match require_admin(&state, req.headers()).await {
        Ok(a) => a,
        Err(resp) => return resp,
    };
    let Ok(body) = axum::body::to_bytes(req.into_body(), 8_192).await else {
        return no_store(StatusCode::PAYLOAD_TOO_LARGE.into_response());
    };
    let form = parse_urlencoded_form(&body);
    if let Err(resp) = require_csrf(&auth, form.get("csrf_token").map(|s| s.as_str())) {
        return resp;
    }

    let Some(key) = &state.config.admin_totp_key else {
        let mut ctx = admin_context(&state, "/admin/security", "Security & 2FA – Admin");
        ctx.insert("username", &auth.user.username);
        ctx.insert("csrf_token", &auth.session.csrf_token);
        ctx.insert("totp_enabled", &(auth.user.totp_enabled == 1));
        ctx.insert("key_configured", &false);
        ctx.insert("pending_secret", "");
        ctx.insert("otpauth_uri", "");
        ctx.insert("remaining_recovery_codes", &0usize);
        ctx.insert("new_recovery_codes", &Vec::<String>::new());
        ctx.insert("error", "ADMIN_TOTP_KEY is not configured on the server.");
        ctx.insert("notice", "");
        return render_admin_template(
            &state,
            "admin_security.html",
            &ctx,
            StatusCode::INTERNAL_SERVER_ERROR,
        );
    };

    let secret_b32 = form.get("secret_base32").map(|s| s.trim()).unwrap_or("");
    let code = form.get("code").map(|s| s.trim()).unwrap_or("");
    let secret_bytes = Secret::Encoded(secret_b32.to_string()).to_bytes().ok();

    let valid = secret_bytes
        .as_deref()
        .is_some_and(|bytes| bytes.len() >= 16 && verify_totp_code(bytes, code));

    if !valid {
        let mut ctx = admin_context(&state, "/admin/security", "Security & 2FA – Admin");
        ctx.insert("username", &auth.user.username);
        ctx.insert("csrf_token", &auth.session.csrf_token);
        ctx.insert("totp_enabled", &false);
        ctx.insert("key_configured", &true);
        ctx.insert("pending_secret", secret_b32);
        ctx.insert(
            "otpauth_uri",
            &format!(
                "otpauth://totp/{}:{}?secret={}&issuer={}",
                state.config.site_host_display(),
                auth.user.username,
                secret_b32,
                state.config.site_host_display()
            ),
        );
        ctx.insert("remaining_recovery_codes", &0usize);
        ctx.insert("new_recovery_codes", &Vec::<String>::new());
        ctx.insert(
            "error",
            "Invalid 6-digit verification code. Please try again.",
        );
        ctx.insert("notice", "");
        return render_admin_template(&state, "admin_security.html", &ctx, StatusCode::BAD_REQUEST);
    }

    let secret_bytes = secret_bytes.unwrap();
    let Ok(encrypted) = encrypt_totp_secret(key, &secret_bytes) else {
        return no_store(render_error_page(&state, StatusCode::INTERNAL_SERVER_ERROR));
    };
    let (plaintext_codes, code_hashes) = generate_recovery_codes(8);
    let hashes_json = serde_json::to_string(&code_hashes).unwrap_or_else(|_| "[]".into());
    let now = Utc::now().to_rfc3339();

    if sqlx::query(
        "UPDATE admin_users SET totp_enabled = 1, totp_secret_enc = ?, recovery_codes_json = ?, updated_at = ? WHERE id = ?",
    )
    .bind(&encrypted)
    .bind(&hashes_json)
    .bind(&now)
    .bind(&auth.user.id)
    .execute(&state.pool)
    .await
    .is_err()
    {
        return no_store(render_error_page(&state, StatusCode::INTERNAL_SERVER_ERROR));
    }

    let mut ctx = admin_context(&state, "/admin/security", "Security & 2FA – Admin");
    ctx.insert("username", &auth.user.username);
    ctx.insert("csrf_token", &auth.session.csrf_token);
    ctx.insert("totp_enabled", &true);
    ctx.insert("key_configured", &true);
    ctx.insert("pending_secret", "");
    ctx.insert("otpauth_uri", "");
    ctx.insert("remaining_recovery_codes", &plaintext_codes.len());
    ctx.insert("new_recovery_codes", &plaintext_codes);
    ctx.insert("error", "");
    ctx.insert(
        "notice",
        "Two-factor authentication is now enabled. Store these one-time recovery codes in a safe place; they will not be shown again.",
    );
    render_admin_template(&state, "admin_security.html", &ctx, StatusCode::OK)
}

pub async fn admin_security_disable_2fa_post(
    State(state): State<Arc<AppState>>,
    req: Request<Body>,
) -> Response {
    let auth = match require_admin(&state, req.headers()).await {
        Ok(a) => a,
        Err(resp) => return resp,
    };
    let Ok(body) = axum::body::to_bytes(req.into_body(), 8_192).await else {
        return no_store(StatusCode::PAYLOAD_TOO_LARGE.into_response());
    };
    let form = parse_urlencoded_form(&body);
    if let Err(resp) = require_csrf(&auth, form.get("csrf_token").map(|s| s.as_str())) {
        return resp;
    }

    let password = form.get("password").map(|s| s.as_str()).unwrap_or("");
    if !verify_password(password, &auth.user.password_hash) {
        let mut ctx = admin_context(&state, "/admin/security", "Security & 2FA – Admin");
        ctx.insert("username", &auth.user.username);
        ctx.insert("csrf_token", &auth.session.csrf_token);
        ctx.insert("totp_enabled", &(auth.user.totp_enabled == 1));
        ctx.insert("key_configured", &state.config.admin_totp_key.is_some());
        ctx.insert("pending_secret", "");
        ctx.insert("otpauth_uri", "");
        ctx.insert("remaining_recovery_codes", &0usize);
        ctx.insert("new_recovery_codes", &Vec::<String>::new());
        ctx.insert("error", "Current password is incorrect.");
        ctx.insert("notice", "");
        return render_admin_template(
            &state,
            "admin_security.html",
            &ctx,
            StatusCode::UNAUTHORIZED,
        );
    }

    let now = Utc::now().to_rfc3339();
    let _ = sqlx::query(
        "UPDATE admin_users SET totp_enabled = 0, totp_secret_enc = NULL, recovery_codes_json = '[]', updated_at = ? WHERE id = ?",
    )
    .bind(&now)
    .bind(&auth.user.id)
    .execute(&state.pool)
    .await;

    no_store(Redirect::to("/admin/security").into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn argon2_password_hash_and_verify() {
        let hash = hash_password("correct-horse-battery").expect("hash");
        assert!(hash.starts_with("$argon2id$"));
        assert!(verify_password("correct-horse-battery", &hash));
        assert!(!verify_password("wrong-password", &hash));
    }

    #[test]
    fn totp_secret_encrypt_decrypt_and_verify_code() {
        let key = [42u8; 32];
        let b32 = generate_totp_secret_base32();
        let raw = Secret::Encoded(b32).to_bytes().unwrap();
        let enc = encrypt_totp_secret(&key, &raw).expect("encrypt");
        let dec = decrypt_totp_secret(&key, &enc).expect("decrypt");
        assert_eq!(dec, raw);

        let totp = TOTP::new(Algorithm::SHA1, 6, 1, 30, raw).unwrap();
        let code = totp.generate_current().unwrap();
        assert!(verify_totp_code(&dec, &code));
        assert!(!verify_totp_code(&dec, "000000"));
    }

    #[test]
    fn slugify_normalizes_titles() {
        assert_eq!(slugify("Hello, Calm Rust World!"), "hello-calm-rust-world");
        assert_eq!(slugify("Đề án"), "de-an");
        assert_eq!(slugify("Ở"), "o");
        assert_eq!(
            slugify("Ở đây có tiếng Việt: Ăn cơm, uống nước, đi dạo!"),
            "o-day-co-tieng-viet-an-com-uong-nuoc-di-dao"
        );
        // NFD decomposed Vietnamese characters
        assert_eq!(slugify("Đe\u{0302}\u{0300} a\u{0301}n"), "de-an");
        assert!(is_valid_slug("hello-calm-rust-world"));
        assert!(is_valid_slug("de-an"));
        assert!(!is_valid_slug("Hello_Bad"));
        assert!(!is_valid_slug(""));
    }
}
