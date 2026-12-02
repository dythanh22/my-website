use anyhow::Context;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SocialLink {
    pub label: String,
    pub short: String,
    pub url: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SiteFeatures {
    #[serde(default = "default_true")]
    pub books: bool,
    #[serde(default = "default_true")]
    pub tools: bool,
    #[serde(default = "default_true")]
    pub bookmarks: bool,
    #[serde(default = "default_true")]
    pub photos: bool,
    #[serde(default = "default_true")]
    pub newsletter: bool,
}

fn default_true() -> bool {
    true
}

impl Default for SiteFeatures {
    fn default() -> Self {
        Self {
            books: true,
            tools: true,
            bookmarks: true,
            photos: true,
            newsletter: true,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SiteProfile {
    pub site_name: String,
    pub short_name: String,
    pub job_title: String,
    pub home_title: String,
    pub home_description: String,
    pub about_description: String,
    pub feed_description: String,
    pub contact_email: String,
    #[serde(default = "default_theme_color")]
    pub theme_color: String,
    pub home_intro_html: String,
    #[serde(default)]
    pub about_intro_paragraphs_html: Vec<String>,
    #[serde(default)]
    pub about_page_paragraphs_html: Vec<String>,
    #[serde(default)]
    pub socials: Vec<SocialLink>,
    #[serde(default)]
    pub newsletter_preview_url: String,
    #[serde(default)]
    pub features: SiteFeatures,
}

fn default_theme_color() -> String {
    "#3182CE".to_string()
}

fn sanitize_profile_html(raw: &str) -> String {
    ammonia::Builder::default()
        .add_tags(&["a", "strong", "em", "code", "br"])
        .add_tag_attributes("a", &["href", "target"])
        .link_rel(Some("noopener noreferrer"))
        .clean(raw)
        .to_string()
}

impl SiteProfile {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let raw = fs::read_to_string(path)
            .with_context(|| format!("Failed reading site profile {}", path.display()))?;
        let mut profile: SiteProfile = serde_json::from_str(&raw)
            .with_context(|| format!("Invalid site profile JSON in {}", path.display()))?;
        profile.home_intro_html = sanitize_profile_html(&profile.home_intro_html);
        profile.about_intro_paragraphs_html = profile
            .about_intro_paragraphs_html
            .iter()
            .map(|p| sanitize_profile_html(p))
            .collect();
        profile.about_page_paragraphs_html = profile
            .about_page_paragraphs_html
            .iter()
            .map(|p| sanitize_profile_html(p))
            .collect();
        Ok(profile)
    }

    pub fn page_title(&self, section: &str) -> String {
        format!("{section} – {}", self.site_name)
    }

    pub fn feed_title(&self) -> String {
        format!("Blog – {}", self.site_name)
    }

    pub fn enabled_static_sitemap_routes(&self) -> Vec<&'static str> {
        let mut routes = vec!["", "/about", "/blog"];
        if self.features.books {
            routes.push("/books");
        }
        if self.features.bookmarks {
            routes.push("/bookmarks");
        }
        if self.features.newsletter {
            routes.push("/newsletter");
        }
        if self.features.photos {
            routes.push("/photos");
        }
        if self.features.tools {
            routes.push("/tools");
        }
        routes
    }
}
