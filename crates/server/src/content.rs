use ammonia::Builder;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;
use syntect::highlighting::ThemeSet;
use syntect::html::{ClassStyle, ClassedHTMLGenerator};
use syntect::parsing::SyntaxSet;
use syntect::util::LinesWithEndings;

static SYNTAX_SET: LazyLock<SyntaxSet> = LazyLock::new(SyntaxSet::load_defaults_newlines);
static _THEME_SET: LazyLock<ThemeSet> = LazyLock::new(ThemeSet::load_defaults);

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RichTextRun {
    pub text: String,
    #[serde(default)]
    pub href: Option<String>,
    #[serde(default)]
    pub bold: bool,
    #[serde(default)]
    pub italic: bool,
    #[serde(default)]
    pub code: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    Paragraph {
        #[serde(default)]
        id: String,
        #[serde(rename = "richText", default)]
        rich_text: Vec<RichTextRun>,
    },
    #[serde(rename = "heading_2")]
    Heading2 {
        #[serde(default)]
        id: String,
        text: String,
    },
    #[serde(rename = "heading_3")]
    Heading3 {
        #[serde(default)]
        id: String,
        text: String,
    },
    Image {
        #[serde(default)]
        id: String,
        media: String,
        #[serde(default)]
        width: Option<i64>,
        #[serde(default)]
        height: Option<i64>,
        #[serde(default)]
        caption: Option<String>,
    },
    Callout {
        #[serde(default)]
        id: String,
        #[serde(default)]
        emoji: Option<String>,
        text: String,
    },
    Code {
        #[serde(default)]
        id: String,
        #[serde(default)]
        language: String,
        #[serde(default)]
        caption: String,
        code: String,
    },
    Table {
        #[serde(default)]
        id: String,
        #[serde(rename = "hasColumnHeader", default)]
        has_column_header: bool,
        #[serde(default)]
        rows: Vec<Vec<String>>,
    },
    Video {
        #[serde(default)]
        id: String,
        url: String,
        #[serde(default)]
        caption: Option<String>,
    },
}

/// Shortens text to at most `max` chars, matching `lib/blog-metadata.ts` `trimDescription`.
pub fn trim_description(text: &str, max: usize) -> String {
    let normalized: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let chars: Vec<char> = normalized.chars().collect();
    if chars.len() <= max {
        return normalized;
    }

    let window: String = chars[..max].iter().collect();
    let sentence_end = [". ", "! ", "? "]
        .iter()
        .filter_map(|needle| window.rfind(needle))
        .max();

    if let Some(byte_idx) = sentence_end {
        let char_pos = window[..byte_idx].chars().count();
        if char_pos >= max / 2 {
            return window[..=byte_idx].to_string();
        }
    }

    let room: String = chars[..max.saturating_sub(1)].iter().collect();
    let cut = match room.rfind(' ') {
        Some(idx) if idx > 0 => &room[..idx],
        _ => room.as_str(),
    };
    let trimmed = cut.trim_end_matches(|c: char| {
        c.is_whitespace() || matches!(c, ',' | ';' | ':' | '.' | '!' | '?' | '–' | '—' | '-')
    });
    format!("{trimmed}…")
}

pub fn extract_fallback_description(blocks: &[ContentBlock]) -> Option<String> {
    for block in blocks {
        if let ContentBlock::Paragraph { rich_text, .. } = block {
            let joined: String = rich_text.iter().map(|r| r.text.as_str()).collect();
            let trimmed = joined.trim();
            if !trimmed.is_empty() {
                return Some(trim_description(trimmed, 160));
            }
        }
    }
    None
}

pub fn extract_youtube_id(url: &str) -> Option<String> {
    let url = url.trim();
    if let Some(rest) = url.strip_prefix("https://youtu.be/") {
        let id = rest.split(['?', '&', '/']).next().unwrap_or("");
        if is_valid_youtube_id(id) {
            return Some(id.to_string());
        }
    }
    if url.contains("youtube.com/watch")
        && let Some(query) = url.split('?').nth(1)
    {
        for pair in query.split('&') {
            if let Some(val) = pair.strip_prefix("v=")
                && is_valid_youtube_id(val)
            {
                return Some(val.to_string());
            }
        }
    }
    if let Some(idx) = url.find("youtube.com/embed/") {
        let rest = &url[idx + "youtube.com/embed/".len()..];
        let id = rest.split(['?', '&', '/']).next().unwrap_or("");
        if is_valid_youtube_id(id) {
            return Some(id.to_string());
        }
    }
    None
}

fn is_valid_youtube_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 32
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn slugify_heading(text: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
    }
    out.trim_end_matches('-').to_string()
}

fn highlight_code(language: &str, code: &str) -> String {
    let lower = language.to_ascii_lowercase();
    let token = match lower.as_str() {
        "typescript" | "ts" | "tsx" => "js",
        "javascript" | "js" | "jsx" => "js",
        "bash" | "sh" | "shell" => "sh",
        "rust" | "rs" => "rs",
        "json" => "json",
        "html" => "html",
        "css" => "css",
        other => other,
    };

    let syntax = SYNTAX_SET
        .find_syntax_by_token(token)
        .unwrap_or_else(|| SYNTAX_SET.find_syntax_plain_text());

    let mut generator =
        ClassedHTMLGenerator::new_with_class_style(syntax, &SYNTAX_SET, ClassStyle::Spaced);
    for line in LinesWithEndings::from(code) {
        if generator
            .parse_html_for_line_which_includes_newline(line)
            .is_err()
        {
            return escape_html(code);
        }
    }
    generator.finalize()
}

fn sanitize_html(raw: &str) -> String {
    let mut tags = HashSet::new();
    for t in [
        "div",
        "p",
        "h2",
        "h3",
        "h4",
        "a",
        "strong",
        "em",
        "code",
        "pre",
        "span",
        "figure",
        "figcaption",
        "img",
        "table",
        "thead",
        "tbody",
        "tr",
        "th",
        "td",
        "button",
        "iframe",
        "ul",
        "ol",
        "li",
        "blockquote",
        "hr",
        "br",
    ] {
        tags.insert(t);
    }

    let mut generic_attrs = HashSet::new();
    generic_attrs.insert("class");
    generic_attrs.insert("id");

    let mut tag_attrs: HashMap<&str, HashSet<&str>> = HashMap::new();
    tag_attrs.insert("a", HashSet::from(["href", "target", "rel"]));
    tag_attrs.insert(
        "img",
        HashSet::from([
            "src",
            "alt",
            "width",
            "height",
            "loading",
            "decoding",
            "fetchpriority",
        ]),
    );
    tag_attrs.insert(
        "button",
        HashSet::from(["type", "data-copy-code", "aria-label"]),
    );
    tag_attrs.insert(
        "iframe",
        HashSet::from([
            "src",
            "title",
            "loading",
            "allow",
            "allowfullscreen",
            "referrerpolicy",
        ]),
    );
    tag_attrs.insert("div", HashSet::from(["role", "aria-label", "tabindex"]));
    tag_attrs.insert("pre", HashSet::from(["tabindex"]));
    tag_attrs.insert("span", HashSet::from(["aria-hidden"]));
    tag_attrs.insert("th", HashSet::from(["scope"]));

    let mut schemes = HashSet::new();
    schemes.insert("http");
    schemes.insert("https");
    schemes.insert("mailto");

    Builder::new()
        .tags(tags)
        .generic_attributes(generic_attrs)
        .tag_attributes(tag_attrs)
        .url_schemes(schemes)
        .link_rel(None)
        .clean(raw)
        .to_string()
}

fn resolve_heading_id(block_id: &str, text: &str, used_ids: &mut HashSet<String>) -> String {
    let trimmed = block_id.trim();
    let base = if !trimmed.is_empty() {
        trimmed.replace('-', "")
    } else {
        let slug = slugify_heading(text);
        if slug.is_empty() {
            "section".to_string()
        } else {
            slug
        }
    };

    if used_ids.insert(base.clone()) {
        return base;
    }

    let mut suffix = 2usize;
    loop {
        let candidate = format!("{base}-{suffix}");
        if used_ids.insert(candidate.clone()) {
            return candidate;
        }
        suffix += 1;
    }
}

/// Renders structured content blocks into a sanitized `<div class="notion-content">` fragment.
/// Never emits a `<main>` landmark.
pub fn render_blocks_html(
    blocks: &[ContentBlock],
    media_sha_by_name: &HashMap<String, (String, Option<i64>, Option<i64>)>,
) -> String {
    let mut html = String::from("<div class=\"notion-content\">\n");
    let mut used_ids: HashSet<String> = HashSet::new();

    for (idx, block) in blocks.iter().enumerate() {
        let is_priority_media = idx < 3;
        match block {
            ContentBlock::Paragraph { rich_text, .. } => {
                html.push_str("<p class=\"notion-text\">");
                for run in rich_text {
                    let mut inner = escape_html(&run.text);
                    if run.code {
                        inner = format!("<code class=\"notion-inline-code\">{inner}</code>");
                    }
                    if run.bold {
                        inner = format!("<strong>{inner}</strong>");
                    }
                    if run.italic {
                        inner = format!("<em>{inner}</em>");
                    }
                    if let Some(href) = &run.href {
                        let escaped_href = escape_html(href);
                        if href.starts_with("http://") || href.starts_with("https://") {
                            html.push_str(&format!(
                                "<a class=\"notion-link\" href=\"{escaped_href}\" target=\"_blank\" rel=\"noopener noreferrer\">{inner}</a>"
                            ));
                        } else {
                            html.push_str(&format!(
                                "<a class=\"notion-link\" href=\"{escaped_href}\">{inner}</a>"
                            ));
                        }
                    } else {
                        html.push_str(&inner);
                    }
                }
                html.push_str("</p>\n");
            }
            ContentBlock::Heading2 { id, text } => {
                let heading_id = resolve_heading_id(id, text, &mut used_ids);
                html.push_str(&format!(
                    "<h2 id=\"{}\" class=\"notion-h notion-h2\">{}</h2>\n",
                    escape_html(&heading_id),
                    escape_html(text)
                ));
            }
            ContentBlock::Heading3 { id, text } => {
                let heading_id = resolve_heading_id(id, text, &mut used_ids);
                html.push_str(&format!(
                    "<h3 id=\"{}\" class=\"notion-h notion-h3\">{}</h3>\n",
                    escape_html(&heading_id),
                    escape_html(text)
                ));
            }
            ContentBlock::Image {
                media,
                width,
                height,
                caption,
                ..
            } => {
                if let Some((sha, db_w, db_h)) = media_sha_by_name.get(media) {
                    let w = width.or(*db_w).unwrap_or(800);
                    let h = height.or(*db_h).unwrap_or(500);
                    let alt = caption.as_deref().unwrap_or("");
                    let loading = if is_priority_media { "eager" } else { "lazy" };
                    let fetchpriority = if is_priority_media {
                        " fetchpriority=\"high\""
                    } else {
                        ""
                    };
                    html.push_str("<figure class=\"notion-asset-wrapper notion-image-figure\">\n");
                    html.push_str(&format!(
                        "  <img class=\"notion-image\" src=\"/media/{sha}\" alt=\"{}\" width=\"{w}\" height=\"{h}\" loading=\"{loading}\" decoding=\"async\"{fetchpriority}>\n",
                        escape_html(alt)
                    ));
                    if let Some(cap) = caption.as_deref().filter(|s| !s.trim().is_empty()) {
                        html.push_str(&format!(
                            "  <figcaption class=\"notion-asset-caption\">{}</figcaption>\n",
                            escape_html(cap)
                        ));
                    }
                    html.push_str("</figure>\n");
                }
            }
            ContentBlock::Callout { emoji, text, .. } => {
                let icon = emoji.as_deref().unwrap_or("💡");
                html.push_str("<div class=\"notion-callout\">\n");
                html.push_str(&format!(
                    "  <span class=\"notion-callout-icon\" aria-hidden=\"true\">{}</span>\n",
                    escape_html(icon)
                ));
                html.push_str(&format!(
                    "  <div class=\"notion-callout-text\">{}</div>\n",
                    escape_html(text)
                ));
                html.push_str("</div>\n");
            }
            ContentBlock::Code {
                language,
                caption,
                code,
                ..
            } => {
                let highlighted = highlight_code(language, code);
                html.push_str("<div class=\"codeblock\">\n");
                if !caption.trim().is_empty() {
                    html.push_str("  <div class=\"codeblock-header\">\n");
                    html.push_str(&format!(
                        "    <span class=\"codeblock-title\">{}</span>\n",
                        escape_html(caption.trim())
                    ));
                    html.push_str(
                        "    <button type=\"button\" class=\"codeblock-copy\" data-copy-code=\"true\" aria-label=\"Copy code\">Copy</button>\n",
                    );
                    html.push_str("  </div>\n");
                }
                html.push_str(&format!(
                    "  <pre class=\"codeblock-pre\" tabindex=\"0\"><code class=\"codeblock-code\">{highlighted}</code></pre>\n"
                ));
                html.push_str("</div>\n");
            }
            ContentBlock::Table {
                has_column_header,
                rows,
                ..
            } => {
                if rows.is_empty() {
                    continue;
                }
                html.push_str("<div class=\"notion-table-scroll\" tabindex=\"0\">\n");
                html.push_str("<table class=\"notion-simple-table\">\n");
                let mut iter = rows.iter();
                if *has_column_header && let Some(header_row) = iter.next() {
                    html.push_str("  <thead><tr>");
                    for cell in header_row {
                        html.push_str(&format!("<th scope=\"col\">{}</th>", escape_html(cell)));
                    }
                    html.push_str("</tr></thead>\n");
                }
                html.push_str("  <tbody>\n");
                for row in iter {
                    html.push_str("    <tr>");
                    for cell in row {
                        html.push_str(&format!("<td>{}</td>", escape_html(cell)));
                    }
                    html.push_str("</tr>\n");
                }
                html.push_str("  </tbody>\n</table>\n</div>\n");
            }
            ContentBlock::Video { url, caption, .. } => {
                if let Some(yt_id) = extract_youtube_id(url) {
                    let embed_url = format!("https://www.youtube-nocookie.com/embed/{yt_id}");
                    let title = caption.as_deref().unwrap_or("Embedded video");
                    html.push_str("<figure class=\"notion-asset-wrapper notion-video-figure\">\n");
                    html.push_str("  <div class=\"aspect-video\">\n");
                    html.push_str(&format!(
                        "    <iframe src=\"{embed_url}\" title=\"{}\" loading=\"lazy\" allow=\"accelerometer; autoplay; clipboard-write; encrypted-media; gyroscope; picture-in-picture\" allowfullscreen referrerpolicy=\"strict-origin-when-cross-origin\"></iframe>\n",
                        escape_html(title)
                    ));
                    html.push_str("  </div>\n");
                    if let Some(cap) = caption.as_deref().filter(|s| !s.trim().is_empty()) {
                        html.push_str(&format!(
                            "  <figcaption class=\"notion-asset-caption\">{}</figcaption>\n",
                            escape_html(cap)
                        ));
                    }
                    html.push_str("</figure>\n");
                }
            }
        }
    }

    html.push_str("</div>");
    sanitize_html(&html)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trim_description_preserves_short_text() {
        assert_eq!(trim_description("  Hello   world. ", 160), "Hello world.");
    }

    #[test]
    fn trim_description_cuts_at_word_boundary_with_ellipsis() {
        let long = "When an article omits an explicit description property, metadata generation trims the opening paragraph cleanly at a word or sentence boundary under one hundred sixty characters so search snippets and OpenGraph cards remain tidy.";
        let out = trim_description(long, 160);
        assert!(out.chars().count() <= 160);
        assert!(out.ends_with('…'));
        assert!(out.contains("under one…"));
    }

    #[test]
    fn codeblock_header_only_renders_when_caption_present() {
        let with_cap = vec![ContentBlock::Code {
            id: "1".into(),
            language: "ts".into(),
            caption: "app.ts".into(),
            code: "const x = 1;".into(),
        }];
        let without_cap = vec![ContentBlock::Code {
            id: "2".into(),
            language: "bash".into(),
            caption: "".into(),
            code: "cargo test".into(),
        }];
        let empty = HashMap::new();
        let html_with = render_blocks_html(&with_cap, &empty);
        let html_without = render_blocks_html(&without_cap, &empty);
        assert!(html_with.contains("codeblock-header"));
        assert!(html_with.contains("Copy"));
        assert!(!html_without.contains("codeblock-header"));
        assert!(!html_without.contains("<main"));
    }

    #[test]
    fn heading_ids_preserve_block_uuid_and_deduplicate_same_text() {
        let blocks = vec![
            ContentBlock::Heading2 {
                id: "10000000-0000-4000-8000-000000000102".into(),
                text: "Visual Rhythm & Media Framing".into(),
            },
            ContentBlock::Heading2 {
                id: "".into(),
                text: "Summary".into(),
            },
            ContentBlock::Heading3 {
                id: "".into(),
                text: "Summary".into(),
            },
        ];
        let html = render_blocks_html(&blocks, &HashMap::new());
        assert!(html.contains("id=\"10000000000040008000000000000102\""));
        assert!(html.contains("id=\"summary\""));
        assert!(html.contains("id=\"summary-2\""));
    }
}
