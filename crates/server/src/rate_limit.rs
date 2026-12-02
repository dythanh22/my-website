use axum::http::HeaderMap;
use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::config::IpCidr;

struct Bucket {
    window: Duration,
    hits: VecDeque<Instant>,
}

pub struct RateLimiter {
    prune_threshold: usize,
    buckets: Mutex<HashMap<(String, String), Bucket>>,
}

impl Default for RateLimiter {
    fn default() -> Self {
        Self::with_prune_threshold(2048)
    }
}

impl RateLimiter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_prune_threshold(prune_threshold: usize) -> Self {
        Self {
            prune_threshold,
            buckets: Mutex::new(HashMap::new()),
        }
    }

    /// Sliding-window check. Returns `true` if allowed, `false` if limit exceeded.
    /// Pruning respects each bucket's own window so short-window scopes never evict
    /// longer-window scopes (e.g., 1m webhook never clears 10m subscriber or 1h suggestion buckets).
    pub fn allow(&self, scope: &str, ip: &str, limit: usize, window: Duration) -> bool {
        self.allow_at(scope, ip, limit, window, Instant::now())
    }

    pub fn allow_at(
        &self,
        scope: &str,
        ip: &str,
        limit: usize,
        window: Duration,
        now: Instant,
    ) -> bool {
        let Ok(mut map) = self.buckets.lock() else {
            return true;
        };

        if map.len() > self.prune_threshold {
            map.retain(|_, bucket| {
                let bucket_cutoff = now.checked_sub(bucket.window).unwrap_or(now);
                while bucket.hits.front().is_some_and(|&t| t <= bucket_cutoff) {
                    bucket.hits.pop_front();
                }
                !bucket.hits.is_empty()
            });
        }

        let cutoff = now.checked_sub(window).unwrap_or(now);
        let key = (scope.to_string(), ip.to_string());
        let bucket = map.entry(key).or_insert_with(|| Bucket {
            window,
            hits: VecDeque::new(),
        });
        bucket.window = window;

        while bucket.hits.front().is_some_and(|&t| t <= cutoff) {
            bucket.hits.pop_front();
        }

        if bucket.hits.len() >= limit {
            return false;
        }
        bucket.hits.push_back(now);
        true
    }
}

fn is_trusted_proxy(ip: IpAddr, trusted: &[IpCidr]) -> bool {
    trusted.iter().any(|cidr| cidr.contains(ip))
}

/// Extracts the real client IP for rate limiting.
/// Only honors `X-Real-IP` / `X-Forwarded-For` when the direct TCP peer belongs to `trusted_proxies`.
/// For `X-Forwarded-For`, selects the rightmost IP that is not itself a trusted proxy so
/// client-injected leading entries cannot bypass rate limits.
pub fn resolve_client_ip(
    peer: Option<IpAddr>,
    headers: &HeaderMap,
    trusted_proxies: &[IpCidr],
) -> String {
    let Some(peer_ip) = peer else {
        return "127.0.0.1".to_string();
    };

    if !is_trusted_proxy(peer_ip, trusted_proxies) {
        return peer_ip.to_string();
    }

    if let Some(real_ip) = headers
        .get("x-real-ip")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<IpAddr>().ok())
        && !is_trusted_proxy(real_ip, trusted_proxies)
    {
        return real_ip.to_string();
    }

    if let Some(xff) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
        let parsed: Vec<IpAddr> = xff
            .split(',')
            .filter_map(|part| part.trim().parse::<IpAddr>().ok())
            .collect();
        if let Some(client) = parsed
            .iter()
            .rev()
            .find(|&&ip| !is_trusted_proxy(ip, trusted_proxies))
        {
            return client.to_string();
        }
    }

    peer_ip.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn enforces_limit_per_scope_and_ip() {
        let rl = RateLimiter::new();
        let win = Duration::from_secs(60);
        assert!(rl.allow("revalidate", "127.0.0.1", 2, win));
        assert!(rl.allow("revalidate", "127.0.0.1", 2, win));
        assert!(!rl.allow("revalidate", "127.0.0.1", 2, win));
        assert!(rl.allow("revalidate", "10.0.0.2", 2, win));
    }

    #[test]
    fn pruning_by_short_window_scope_preserves_long_window_buckets() {
        let rl = RateLimiter::with_prune_threshold(2);
        let t0 = Instant::now();
        let one_hour = Duration::from_secs(3600);
        let one_min = Duration::from_secs(60);

        assert!(rl.allow_at("suggestion", "203.0.113.10", 1, one_hour, t0));
        assert!(!rl.allow_at("suggestion", "203.0.113.10", 1, one_hour, t0));

        assert!(rl.allow_at("revalidate", "198.51.100.1", 30, one_min, t0));
        assert!(rl.allow_at("revalidate", "198.51.100.2", 30, one_min, t0));

        let t_plus_5m = t0 + Duration::from_secs(300);
        assert!(rl.allow_at("revalidate", "198.51.100.3", 30, one_min, t_plus_5m));

        assert!(!rl.allow_at("suggestion", "203.0.113.10", 1, one_hour, t_plus_5m));
    }

    #[test]
    fn ignores_forwarded_headers_from_untrusted_peer_and_uses_rightmost_from_trusted() {
        let trusted = crate::config::parse_trusted_proxy_cidrs("127.0.0.1/32,172.16.0.0/12");
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_static("1.1.1.1, 198.51.100.42"),
        );

        // Untrusted direct peer cannot spoof IP via X-Forwarded-For
        let untrusted_peer: IpAddr = "203.0.113.9".parse().unwrap();
        assert_eq!(
            resolve_client_ip(Some(untrusted_peer), &headers, &trusted),
            "203.0.113.9"
        );

        // Trusted Caddy peer picks rightmost untrusted IP in XFF (defeating leading spoofing)
        let caddy_peer: IpAddr = "172.18.0.2".parse().unwrap();
        assert_eq!(
            resolve_client_ip(Some(caddy_peer), &headers, &trusted),
            "198.51.100.42"
        );

        // X-Real-IP from trusted Caddy peer is honored
        let mut real_headers = HeaderMap::new();
        real_headers.insert("x-real-ip", HeaderValue::from_static("198.51.100.77"));
        assert_eq!(
            resolve_client_ip(Some(caddy_peer), &real_headers, &trusted),
            "198.51.100.77"
        );
    }
}
