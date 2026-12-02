-- M2 schema upgrade: books, tools, bookmarks, photos

CREATE TABLE IF NOT EXISTS books (
    id TEXT PRIMARY KEY NOT NULL,
    title TEXT NOT NULL,
    author TEXT NOT NULL DEFAULT '',
    rating INTEGER,
    is_favorite INTEGER NOT NULL DEFAULT 0 CHECK (is_favorite IN (0, 1)),
    is_read INTEGER NOT NULL DEFAULT 0 CHECK (is_read IN (0, 1)),
    date_read TEXT,
    cover_media_id TEXT REFERENCES media_assets(id) ON DELETE SET NULL,
    external_cover_url TEXT,
    source_id TEXT UNIQUE
);

CREATE INDEX IF NOT EXISTS idx_books_read_date ON books(is_read, date_read DESC, title ASC);
CREATE INDEX IF NOT EXISTS idx_books_fav_date ON books(is_favorite, date_read DESC, title ASC);

CREATE TABLE IF NOT EXISTS tools (
    id TEXT PRIMARY KEY NOT NULL,
    public_record_id TEXT NOT NULL,
    public_file_id TEXT NOT NULL,
    name TEXT NOT NULL,
    description TEXT NOT NULL DEFAULT '',
    platform TEXT NOT NULL,
    link TEXT NOT NULL,
    is_affiliate INTEGER NOT NULL DEFAULT 0 CHECK (is_affiliate IN (0, 1)),
    sort_key INTEGER NOT NULL DEFAULT 0,
    icon_media_id TEXT REFERENCES media_assets(id) ON DELETE SET NULL,
    external_icon_url TEXT,
    icon_tint TEXT,
    source_id TEXT UNIQUE
);

CREATE INDEX IF NOT EXISTS idx_tools_platform_sort ON tools(platform, sort_key DESC, id ASC);
CREATE UNIQUE INDEX IF NOT EXISTS idx_tools_public_ids ON tools(public_record_id, public_file_id);

CREATE TABLE IF NOT EXISTS bookmarks (
    id TEXT PRIMARY KEY NOT NULL,
    title TEXT NOT NULL,
    excerpt TEXT NOT NULL DEFAULT '',
    link TEXT NOT NULL,
    bookmark_type TEXT NOT NULL DEFAULT 'link',
    cover_media_id TEXT REFERENCES media_assets(id) ON DELETE SET NULL,
    cover_url TEXT,
    created_at TEXT NOT NULL,
    is_important INTEGER NOT NULL DEFAULT 1 CHECK (is_important IN (0, 1)),
    source_id TEXT UNIQUE
);

CREATE INDEX IF NOT EXISTS idx_bookmarks_important_created
    ON bookmarks(is_important, created_at DESC, id ASC);

CREATE TABLE IF NOT EXISTS photos (
    id TEXT PRIMARY KEY NOT NULL,
    trip_name TEXT NOT NULL,
    media_id TEXT REFERENCES media_assets(id) ON DELETE SET NULL,
    external_url TEXT,
    width INTEGER,
    height INTEGER,
    caption TEXT,
    taken_at TEXT,
    source_id TEXT UNIQUE
);

CREATE INDEX IF NOT EXISTS idx_photos_trip_taken ON photos(trip_name, taken_at ASC, id ASC);
