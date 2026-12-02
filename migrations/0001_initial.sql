-- Core M1 schema: media_assets and contents (posts + standalone pages)

CREATE TABLE IF NOT EXISTS media_assets (
    id TEXT PRIMARY KEY NOT NULL,
    sha256 TEXT NOT NULL UNIQUE,
    storage_path TEXT NOT NULL,
    mime_type TEXT NOT NULL,
    width INTEGER,
    height INTEGER,
    dominant_tint TEXT,
    alt_default TEXT,
    created_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_media_assets_sha256 ON media_assets(sha256);

CREATE TABLE IF NOT EXISTS contents (
    id TEXT PRIMARY KEY NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('post', 'page')),
    slug TEXT NOT NULL,
    title TEXT NOT NULL,
    description TEXT,
    status TEXT NOT NULL CHECK (status IN ('draft', 'published')),
    published_at TEXT,
    modified_at TEXT,
    is_featured INTEGER NOT NULL DEFAULT 0 CHECK (is_featured IN (0, 1)),
    show_navigation INTEGER NOT NULL DEFAULT 0 CHECK (show_navigation IN (0, 1)),
    cover_media_id TEXT REFERENCES media_assets(id) ON DELETE SET NULL,
    cover_video_url TEXT,
    cover_icon TEXT,
    social_media_id TEXT REFERENCES media_assets(id) ON DELETE SET NULL,
    source_id TEXT UNIQUE,
    body_blocks_json TEXT NOT NULL DEFAULT '[]',
    body_html TEXT NOT NULL DEFAULT '',
    UNIQUE (kind, slug)
);

CREATE INDEX IF NOT EXISTS idx_contents_kind_status_pub
    ON contents(kind, status, published_at DESC, slug ASC);
CREATE INDEX IF NOT EXISTS idx_contents_slug ON contents(slug);
