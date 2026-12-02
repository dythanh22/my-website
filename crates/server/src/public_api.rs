use axum::body::Body;
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use chrono::Utc;
use serde_json::{Map, Value, json};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

use crate::AppState;
use crate::rate_limit::resolve_client_ip;

pub const MAX_BODY_BYTES: usize = 16_384;
pub const HONEYPOT_FIELD: &str = "company_website";
pub const GENERIC_UPSTREAM_ERROR: &str = "Something went wrong. Please try again later.";
pub const RATE_LIMIT_ERROR: &str = "Too many requests. Please try again later.";
pub const INVALID_REQUEST_ERROR: &str = "Invalid request.";

pub const SUBSCRIBE_LIMIT: usize = 5;
pub const SUBSCRIBE_WINDOW: Duration = Duration::from_secs(10 * 60);
pub const SUGGESTION_LIMIT: usize = 5;
pub const SUGGESTION_WINDOW: Duration = Duration::from_secs(60 * 60);

const EMAIL_MAX_LEN: usize = 254;
const REFERRER_MAX_LEN: usize = 2_048;
const TITLE_MAX_LEN: usize = 200;
const AUTHOR_MAX_LEN: usize = 200;
const MESSAGE_MAX_LEN: usize = 2_000;

fn json_no_store(status: StatusCode, body: Value) -> Response {
    let mut res = (status, axum::Json(body)).into_response();
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

fn is_valid_email(email: &str) -> bool {
    if email.chars().any(char::is_whitespace) {
        return false;
    }
    let parts: Vec<&str> = email.split('@').collect();
    if parts.len() != 2 || parts[0].is_empty() || parts[1].is_empty() {
        return false;
    }
    let domain = parts[1];
    if !domain.contains('.') || domain.starts_with('.') || domain.ends_with('.') {
        return false;
    }
    true
}

fn read_bounded_string(
    value: Option<&Value>,
    max_len: usize,
    required: bool,
    label: &str,
) -> Result<Option<String>, String> {
    let Some(val) = value else {
        return if required {
            Err(format!("{label} is required."))
        } else {
            Ok(None)
        };
    };

    if val.is_null() {
        return if required {
            Err(format!("{label} is required."))
        } else {
            Ok(None)
        };
    }

    let Some(s) = val.as_str() else {
        return Err(INVALID_REQUEST_ERROR.to_string());
    };

    let trimmed = s.trim();
    if trimmed.is_empty() {
        return if required {
            Err(format!("{label} is required."))
        } else {
            Ok(None)
        };
    }

    if trimmed.chars().count() > max_len {
        return Err(format!("{label} is too long."));
    }

    Ok(Some(trimmed.to_string()))
}

fn check_honeypot_type(obj: &Map<String, Value>) -> Result<(), String> {
    if let Some(hp) = obj.get(HONEYPOT_FIELD)
        && !hp.is_null()
        && !hp.is_string()
    {
        return Err(INVALID_REQUEST_ERROR.to_string());
    }
    Ok(())
}

enum GuardOutcome {
    EarlyResponse(Response),
    Body(Map<String, Value>),
}

async fn guard_public_post(
    state: &AppState,
    req: axum::http::Request<Body>,
    scope: &str,
    limit: usize,
    window: Duration,
    honeypot_status: StatusCode,
) -> GuardOutcome {
    let peer_ip = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0.ip());
    let client_ip = resolve_client_ip(peer_ip, req.headers(), &state.config.trusted_proxy_cidrs);

    // 1. Body size limit (16 KiB) on Content-Length AND actual bytes read
    if let Some(len) = req
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<usize>().ok())
        && len > MAX_BODY_BYTES
    {
        return GuardOutcome::EarlyResponse(json_no_store(
            StatusCode::PAYLOAD_TOO_LARGE,
            json!({ "error": INVALID_REQUEST_ERROR }),
        ));
    }

    let bytes = match axum::body::to_bytes(req.into_body(), MAX_BODY_BYTES).await {
        Ok(b) => b,
        Err(_) => {
            return GuardOutcome::EarlyResponse(json_no_store(
                StatusCode::PAYLOAD_TOO_LARGE,
                json!({ "error": INVALID_REQUEST_ERROR }),
            ));
        }
    };

    // 2. Valid JSON plain object
    let payload: Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(_) => {
            return GuardOutcome::EarlyResponse(json_no_store(
                StatusCode::BAD_REQUEST,
                json!({ "error": INVALID_REQUEST_ERROR }),
            ));
        }
    };
    let Some(obj) = payload.as_object().cloned() else {
        return GuardOutcome::EarlyResponse(json_no_store(
            StatusCode::BAD_REQUEST,
            json!({ "error": INVALID_REQUEST_ERROR }),
        ));
    };

    // 3. Honeypot check BEFORE rate limit (non-empty string returns fake success immediately)
    if let Some(hp) = obj.get(HONEYPOT_FIELD).and_then(|v| v.as_str())
        && !hp.trim().is_empty()
    {
        tracing::info!(scope = %scope, "Honeypot tripped on public POST");
        return GuardOutcome::EarlyResponse(json_no_store(honeypot_status, json!({ "error": "" })));
    }

    // 4. Rate limit by real client IP
    if !state.rate_limiter.allow(scope, &client_ip, limit, window) {
        return GuardOutcome::EarlyResponse(json_no_store(
            StatusCode::TOO_MANY_REQUESTS,
            json!({ "error": RATE_LIMIT_ERROR }),
        ));
    }

    GuardOutcome::Body(obj)
}

pub async fn add_subscriber_handler(
    State(state): State<Arc<AppState>>,
    req: axum::http::Request<Body>,
) -> Response {
    if !state.profile.features.newsletter {
        return json_no_store(
            StatusCode::NOT_FOUND,
            json!({ "error": "Newsletter is disabled." }),
        );
    }

    let obj = match guard_public_post(
        &state,
        req,
        "add-subscriber",
        SUBSCRIBE_LIMIT,
        SUBSCRIBE_WINDOW,
        StatusCode::CREATED,
    )
    .await
    {
        GuardOutcome::EarlyResponse(res) => return res,
        GuardOutcome::Body(obj) => obj,
    };

    // 5. Field validation (including honeypot non-string type check)
    if let Err(err) = check_honeypot_type(&obj) {
        return json_no_store(StatusCode::BAD_REQUEST, json!({ "error": err }));
    }

    let email = match read_bounded_string(obj.get("email"), EMAIL_MAX_LEN, true, "Email") {
        Ok(Some(v)) if is_valid_email(&v) => v,
        Ok(_) => {
            return json_no_store(
                StatusCode::BAD_REQUEST,
                json!({ "error": "Enter a valid email address." }),
            );
        }
        Err(err) if err == "Email is required." || err == INVALID_REQUEST_ERROR => {
            return json_no_store(StatusCode::BAD_REQUEST, json!({ "error": err }));
        }
        Err(_) => {
            return json_no_store(
                StatusCode::BAD_REQUEST,
                json!({ "error": "Enter a valid email address." }),
            );
        }
    };

    if let Err(err) =
        read_bounded_string(obj.get("referrer_url"), REFERRER_MAX_LEN, false, "Referrer")
    {
        return json_no_store(StatusCode::BAD_REQUEST, json!({ "error": err }));
    }

    // 6. Upstream Buttondown call
    let Some(api_key) = state.config.buttondown_api_key.as_deref() else {
        tracing::error!("Buttondown subscribe failed: BUTTONDOWN_API_KEY is unset");
        return json_no_store(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "error": GENERIC_UPSTREAM_ERROR }),
        );
    };

    let upstream = state
        .http_client
        .post(&state.config.buttondown_api_url)
        .timeout(Duration::from_secs(5))
        .header(header::AUTHORIZATION, format!("Token {api_key}"))
        .json(&json!({ "email": email }))
        .send()
        .await;

    match upstream {
        Ok(resp) if resp.status().is_success() => {
            json_no_store(StatusCode::CREATED, json!({ "error": "" }))
        }
        Ok(resp) => {
            tracing::error!(status = %resp.status(), "Buttondown subscribe failed with non-2xx status");
            json_no_store(
                StatusCode::BAD_GATEWAY,
                json!({ "error": GENERIC_UPSTREAM_ERROR }),
            )
        }
        Err(err) => {
            tracing::error!(error = %err, timeout = err.is_timeout(), "Buttondown subscribe transport error");
            let status = if err.is_timeout() {
                StatusCode::GATEWAY_TIMEOUT
            } else {
                StatusCode::BAD_GATEWAY
            };
            json_no_store(status, json!({ "error": GENERIC_UPSTREAM_ERROR }))
        }
    }
}

pub async fn send_suggestion_handler(
    State(state): State<Arc<AppState>>,
    req: axum::http::Request<Body>,
) -> Response {
    let obj = match guard_public_post(
        &state,
        req,
        "send-suggestion",
        SUGGESTION_LIMIT,
        SUGGESTION_WINDOW,
        StatusCode::OK,
    )
    .await
    {
        GuardOutcome::EarlyResponse(res) => return res,
        GuardOutcome::Body(obj) => obj,
    };

    // 5. Field validation
    if let Err(err) = check_honeypot_type(&obj) {
        return json_no_store(StatusCode::BAD_REQUEST, json!({ "error": err }));
    }

    let title = match read_bounded_string(obj.get("title"), TITLE_MAX_LEN, true, "Title") {
        Ok(Some(v)) => v,
        Ok(None) => {
            return json_no_store(
                StatusCode::BAD_REQUEST,
                json!({ "error": "Title is required." }),
            );
        }
        Err(err) => return json_no_store(StatusCode::BAD_REQUEST, json!({ "error": err })),
    };

    let author = match read_bounded_string(obj.get("author"), AUTHOR_MAX_LEN, true, "Author") {
        Ok(Some(v)) => v,
        Ok(None) => {
            return json_no_store(
                StatusCode::BAD_REQUEST,
                json!({ "error": "Author is required." }),
            );
        }
        Err(err) => return json_no_store(StatusCode::BAD_REQUEST, json!({ "error": err })),
    };

    let message = match read_bounded_string(obj.get("message"), MESSAGE_MAX_LEN, false, "Message") {
        Ok(v) => v,
        Err(err) => return json_no_store(StatusCode::BAD_REQUEST, json!({ "error": err })),
    };

    // 6. Store locally in SQLite book_suggestions (replaces Airtable per Section 3 #3)
    let id = Uuid::new_v4().to_string();
    let now = Utc::now().to_rfc3339();
    let res = sqlx::query(
        "INSERT INTO book_suggestions (id, title, author, message, created_at) VALUES (?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(&title)
    .bind(&author)
    .bind(&message)
    .bind(&now)
    .execute(&state.pool)
    .await;

    match res {
        Ok(_) => json_no_store(StatusCode::OK, json!({ "error": "" })),
        Err(err) => {
            tracing::error!(error = %err, "Failed saving book suggestion to SQLite");
            json_no_store(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": GENERIC_UPSTREAM_ERROR }),
            )
        }
    }
}
