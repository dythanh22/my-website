use sha2::{Digest, Sha256};
use std::env;
use std::net::IpAddr;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IpCidr {
    pub network: IpAddr,
    pub prefix_len: u8,
}

impl IpCidr {
    pub fn parse(raw: &str) -> Option<Self> {
        let s = raw.trim();
        if s.is_empty() {
            return None;
        }
        if let Some((ip_part, prefix_part)) = s.split_once('/') {
            let network: IpAddr = ip_part.trim().parse().ok()?;
            let prefix_len: u8 = prefix_part.trim().parse().ok()?;
            let max = match network {
                IpAddr::V4(_) => 32,
                IpAddr::V6(_) => 128,
            };
            if prefix_len > max {
                return None;
            }
            Some(Self {
                network,
                prefix_len,
            })
        } else {
            let network: IpAddr = s.parse().ok()?;
            let prefix_len = match network {
                IpAddr::V4(_) => 32,
                IpAddr::V6(_) => 128,
            };
            Some(Self {
                network,
                prefix_len,
            })
        }
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        match (self.network, ip) {
            (IpAddr::V4(net), IpAddr::V4(target)) => {
                if self.prefix_len == 0 {
                    return true;
                }
                let mask = u32::MAX << (32 - self.prefix_len);
                (u32::from(net) & mask) == (u32::from(target) & mask)
            }
            (IpAddr::V6(net), IpAddr::V6(target)) => {
                if self.prefix_len == 0 {
                    return true;
                }
                let mask = u128::MAX << (128 - self.prefix_len);
                (u128::from(net) & mask) == (u128::from(target) & mask)
            }
            _ => false,
        }
    }
}

pub fn parse_trusted_proxy_cidrs(raw: &str) -> Vec<IpCidr> {
    if raw.trim().eq_ignore_ascii_case("none") {
        return Vec::new();
    }
    raw.split(',').filter_map(IpCidr::parse).collect()
}

pub fn parse_totp_key(raw: &str) -> Option<[u8; 32]> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.len() == 64
        && let Ok(bytes) = hex::decode(trimmed)
        && bytes.len() == 32
    {
        let mut key = [0u8; 32];
        key.copy_from_slice(&bytes);
        return Some(key);
    }
    let digest = Sha256::digest(trimmed.as_bytes());
    let mut key = [0u8; 32];
    key.copy_from_slice(&digest);
    Some(key)
}

#[derive(Debug, Clone)]
pub struct AppConfig {
    pub host: String,
    pub port: u16,
    pub database_url: String,
    pub media_dir: PathBuf,
    pub og_cache_dir: PathBuf,
    pub static_dir: PathBuf,
    pub static_override_dir: Option<PathBuf>,
    pub templates_dir: PathBuf,
    pub data_dir: PathBuf,
    pub assets_dir: PathBuf,
    pub site_url: String,
    pub revalidate_secret: Option<String>,
    pub openlibrary_base_url: Option<String>,
    pub allow_loopback_upstream: bool,
    pub trusted_proxy_cidrs: Vec<IpCidr>,
    pub buttondown_api_key: Option<String>,
    pub buttondown_api_url: String,
    pub admin_totp_key: Option<[u8; 32]>,
    pub media_max_concurrent: usize,
}

impl AppConfig {
    pub fn from_env() -> Self {
        let host = env::var("HOST").unwrap_or_else(|_| "127.0.0.1".to_string());
        let port = env::var("PORT")
            .ok()
            .and_then(|v| v.parse::<u16>().ok())
            .unwrap_or(3100);
        let database_url = env::var("DATABASE_URL")
            .unwrap_or_else(|_| "sqlite://var/site.db?mode=rwc".to_string());
        let media_dir = env::var("MEDIA_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("var/media"));
        let og_cache_dir = env::var("OG_CACHE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("var/og-cache"));
        let static_dir = env::var("STATIC_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("static"));
        let static_override_dir = env::var("STATIC_OVERRIDE_DIR")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from);
        let templates_dir = env::var("TEMPLATES_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("templates"));
        let data_dir = env::var("DATA_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("data"));
        let assets_dir = env::var("ASSETS_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("assets"));
        let default_host = if host == "0.0.0.0" {
            "127.0.0.1"
        } else {
            host.as_str()
        };
        let site_url = env::var("SITE_URL")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| format!("http://{default_host}:{port}"))
            .trim_end_matches('/')
            .to_string();
        let revalidate_secret = env::var("REVALIDATE_SECRET")
            .ok()
            .filter(|v| !v.trim().is_empty());
        let openlibrary_base_url = env::var("OPENLIBRARY_BASE_URL")
            .ok()
            .filter(|v| !v.trim().is_empty());
        let trusted_proxy_raw =
            env::var("TRUSTED_PROXY_CIDRS").unwrap_or_else(|_| "127.0.0.1/32,::1/128".to_string());
        let trusted_proxy_cidrs = parse_trusted_proxy_cidrs(&trusted_proxy_raw);
        let buttondown_api_key = env::var("BUTTONDOWN_API_KEY")
            .ok()
            .filter(|v| !v.trim().is_empty());
        let buttondown_api_url = env::var("BUTTONDOWN_API_URL")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| "https://api.buttondown.email/v1/subscribers".to_string());
        let admin_totp_key = env::var("ADMIN_TOTP_KEY")
            .ok()
            .and_then(|v| parse_totp_key(&v));
        let media_max_concurrent = env::var("MEDIA_MAX_CONCURRENT")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|n| (1..=16).contains(n))
            .unwrap_or(2);

        Self {
            host,
            port,
            database_url,
            media_dir,
            og_cache_dir,
            static_dir,
            static_override_dir,
            templates_dir,
            data_dir,
            assets_dir,
            site_url,
            revalidate_secret,
            openlibrary_base_url,
            allow_loopback_upstream: false,
            trusted_proxy_cidrs,
            buttondown_api_key,
            buttondown_api_url,
            admin_totp_key,
            media_max_concurrent,
        }
    }

    pub fn absolute_url(&self, path: &str) -> String {
        if path == "/" || path.is_empty() {
            self.site_url.clone()
        } else if path.starts_with('/') {
            format!("{}{}", self.site_url, path)
        } else {
            format!("{}/{}", self.site_url, path)
        }
    }

    pub fn site_host_display(&self) -> String {
        url::Url::parse(&self.site_url)
            .ok()
            .and_then(|u| u.host_str().map(ToOwned::to_owned))
            .unwrap_or_else(|| "localhost".to_string())
    }

    pub fn is_https(&self) -> bool {
        self.site_url.starts_with("https://")
    }
}
