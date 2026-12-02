use anyhow::{Context, bail};
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use resvg::tiny_skia::Pixmap;
use resvg::usvg::{self, fontdb};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::Path as StdPath;
use std::sync::Arc;

use crate::AppState;
use crate::db::get_published_post_by_slug;
use crate::feeds::escape_xml;

const OG_WIDTH: u32 = 1200;
const OG_HEIGHT: u32 = 630;
const THEME_COLOR: &str = "#3182CE";

pub struct OgRenderer {
    fontdb: Arc<fontdb::Database>,
}

impl OgRenderer {
    pub fn load(assets_dir: &StdPath) -> anyhow::Result<Self> {
        let mut db = fontdb::Database::new();
        let regular = assets_dir.join("fonts/og-sans-regular.ttf");
        let bold = assets_dir.join("fonts/og-sans-bold.ttf");
        if regular.exists() {
            db.load_font_file(&regular)
                .with_context(|| format!("Failed loading OG font {}", regular.display()))?;
        }
        if bold.exists() {
            db.load_font_file(&bold)
                .with_context(|| format!("Failed loading OG font {}", bold.display()))?;
        }
        if db.is_empty() {
            db.load_system_fonts();
        }
        Ok(Self {
            fontdb: Arc::new(db),
        })
    }

    pub fn build_blog_card_svg(title: &str, host_label: &str) -> String {
        let lines = wrap_title(title, 26, 3);
        let mut title_tspans = String::new();
        let start_y: i32 = match lines.len() {
            1 => 340,
            2 => 300,
            _ => 260,
        };
        for (idx, line) in lines.iter().enumerate() {
            let y = start_y + (idx as i32) * 80;
            title_tspans.push_str(&format!(
                "<text x=\"80\" y=\"{y}\" font-family=\"Liberation Sans\" font-size=\"64\" font-weight=\"700\" fill=\"#1a202c\">{}</text>\n",
                escape_xml(line)
            ));
        }

        format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="{OG_WIDTH}" height="{OG_HEIGHT}" viewBox="0 0 {OG_WIDTH} {OG_HEIGHT}">
  <rect x="0" y="0" width="{OG_WIDTH}" height="{OG_HEIGHT}" fill="#ffffff"/>
  <rect x="0" y="0" width="{OG_WIDTH}" height="16" fill="{THEME_COLOR}"/>
  <text x="80" y="116" font-family="Liberation Sans" font-size="28" font-weight="400" fill="{THEME_COLOR}">Blog</text>
  {title_tspans}
  <text x="80" y="556" font-family="Liberation Sans" font-size="30" font-weight="400" fill="#4a5568">{}</text>
</svg>"##,
            escape_xml(host_label)
        )
    }

    pub fn render_blog_card(&self, title: &str, host_label: &str) -> anyhow::Result<Vec<u8>> {
        let svg = Self::build_blog_card_svg(title, host_label);

        let opt = usvg::Options {
            fontdb: self.fontdb.clone(),
            ..usvg::Options::default()
        };
        let tree = usvg::Tree::from_str(&svg, &opt).context("Failed parsing OG SVG")?;
        let mut pixmap = Pixmap::new(OG_WIDTH, OG_HEIGHT).context("Failed allocating OG pixmap")?;
        resvg::render(&tree, usvg::Transform::default(), &mut pixmap.as_mut());
        let png = pixmap.encode_png().context("Failed encoding OG PNG")?;
        if png.is_empty() {
            bail!("Rendered OG PNG was empty");
        }
        Ok(png)
    }
}

fn wrap_title(title: &str, max_chars_per_line: usize, max_lines: usize) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();

    for word in title.split_whitespace() {
        let candidate_len = if current.is_empty() {
            word.chars().count()
        } else {
            current.chars().count() + 1 + word.chars().count()
        };

        if candidate_len <= max_chars_per_line || current.is_empty() {
            if !current.is_empty() {
                current.push(' ');
            }
            current.push_str(word);
        } else {
            lines.push(current);
            if lines.len() == max_lines {
                if let Some(last) = lines.last_mut()
                    && !last.ends_with('…')
                {
                    last.push('…');
                }
                return lines;
            }
            current = word.to_string();
        }
    }

    if !current.is_empty() && lines.len() < max_lines {
        lines.push(current);
    }
    if lines.is_empty() {
        lines.push(title.to_string());
    }
    lines
}

pub fn clear_og_cache_dir(cache_dir: &StdPath) {
    if let Ok(entries) = fs::read_dir(cache_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.extension().and_then(|e| e.to_str()) == Some("png") {
                let _ = fs::remove_file(p);
            }
        }
    }
}

pub async fn og_blog_handler(
    State(state): State<Arc<AppState>>,
    Path(slug): Path<String>,
) -> Response {
    // Section 1.2 #1: Draft posts return 404 on public OG endpoint as well.
    let post = match get_published_post_by_slug(&state.pool, &slug).await {
        Ok(Some(row)) => row,
        Ok(None) => return (StatusCode::NOT_FOUND, "Not found").into_response(),
        Err(err) => {
            tracing::error!(slug = %slug, error = %err, "DB error on /og/blog/{slug}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    let host_label = state.config.site_host_display();
    let cache_key = hex::encode(Sha256::digest(
        format!(
            "{}|{}|{}|{}",
            post.slug,
            post.title,
            post.modified_at.as_deref().unwrap_or(""),
            host_label
        )
        .as_bytes(),
    ));
    let cache_file = state.config.og_cache_dir.join(format!("{cache_key}.png"));

    let png_bytes = if let Ok(cached) = tokio::fs::read(&cache_file).await {
        cached
    } else {
        let renderer = state.og_renderer.clone();
        let title = post.title.clone();
        let host = host_label.clone();
        let rendered =
            match tokio::task::spawn_blocking(move || renderer.render_blog_card(&title, &host))
                .await
            {
                Ok(Ok(bytes)) => bytes,
                Ok(Err(err)) => {
                    tracing::error!(slug = %slug, error = %err, "Failed rendering OG PNG");
                    return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                }
                Err(err) => {
                    tracing::error!(slug = %slug, error = %err, "OG render task panicked");
                    return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                }
            };

        if tokio::fs::create_dir_all(&state.config.og_cache_dir)
            .await
            .is_ok()
        {
            let _ = tokio::fs::write(&cache_file, &rendered).await;
        }
        rendered
    };

    let mut res = Response::new(Body::from(png_bytes));
    res.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static("image/png"));
    res.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(
            "public, max-age=3600, s-maxage=86400, stale-while-revalidate=604800",
        ),
    );
    res
}
