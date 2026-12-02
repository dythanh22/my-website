use axum::body::Body;
use axum::http::{HeaderName, HeaderValue, Request, Response};
use axum::middleware::Next;
use serde::Serialize;

const CSP_REPORT_ONLY: &str = concat!(
    "default-src 'self'; ",
    "script-src 'self' 'unsafe-inline'; ",
    "style-src 'self' 'unsafe-inline'; ",
    "img-src 'self' data: blob: https://i.ytimg.com; ",
    "font-src 'self' data:; ",
    "connect-src 'self'; ",
    "frame-src https://www.youtube.com https://www.youtube-nocookie.com https://player.vimeo.com https://buttondown.email; ",
    "media-src 'self' blob:; ",
    "worker-src 'self' blob:; ",
    "object-src 'none'; ",
    "base-uri 'self'; ",
    "form-action 'self'; ",
    "frame-ancestors 'none'"
);

const PERMISSIONS_POLICY: &str = concat!(
    "accelerometer=(), camera=(), geolocation=(), gyroscope=(), magnetometer=(), ",
    "microphone=(), payment=(), usb=(), bluetooth=(), midi=(), interest-cohort=(), ",
    "fullscreen=(self \"https://www.youtube.com\" \"https://www.youtube-nocookie.com\" \"https://player.vimeo.com\")"
);

pub async fn security_headers_middleware(req: Request<Body>, next: Next) -> Response<Body> {
    let mut res = next.run(req).await;
    let headers = res.headers_mut();

    headers.insert(
        HeaderName::from_static("content-security-policy-report-only"),
        HeaderValue::from_static(CSP_REPORT_ONLY),
    );
    headers.insert(
        HeaderName::from_static("x-frame-options"),
        HeaderValue::from_static("DENY"),
    );
    headers.insert(
        HeaderName::from_static("referrer-policy"),
        HeaderValue::from_static("strict-origin-when-cross-origin"),
    );
    headers.insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        HeaderName::from_static("permissions-policy"),
        HeaderValue::from_static(PERMISSIONS_POLICY),
    );
    headers.insert(
        HeaderName::from_static("cross-origin-embedder-policy"),
        HeaderValue::from_static("unsafe-none"),
    );

    res
}

/// Serializes JSON-LD safely for `<script type="application/ld+json">` by escaping `<` as `\u003c`.
pub fn serialize_json_ld<T: Serialize>(value: &T) -> String {
    serde_json::to_string(value)
        .unwrap_or_else(|_| "{}".to_string())
        .replace('<', "\\u003c")
}
