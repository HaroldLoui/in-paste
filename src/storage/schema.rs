//! v1 schema。所有 DDL 在 `BEGIN IMMEDIATE` 中执行，版本号与 DDL 一起提交。

pub const SCHEMA_VERSION: i64 = 1;

pub const SCHEMA_V1: &str = r#"
CREATE TABLE clips (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    kind TEXT NOT NULL CHECK (kind IN ('text', 'link', 'image', 'file')),
    title TEXT NOT NULL,
    text_body TEXT,
    content_digest BLOB NOT NULL CHECK (length(content_digest) = 32),
    byte_size INTEGER NOT NULL CHECK (byte_size >= 0),
    image_width INTEGER CHECK (image_width > 0),
    image_height INTEGER CHECK (image_height > 0),
    file_count INTEGER CHECK (file_count > 0),
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    activity_seq INTEGER NOT NULL UNIQUE CHECK (activity_seq > 0),
    pinned INTEGER NOT NULL DEFAULT 0 CHECK (pinned IN (0, 1)),
    CHECK ((text_body IS NOT NULL) = (kind IN ('text', 'link'))),
    CHECK ((image_width IS NOT NULL) = (kind = 'image')),
    CHECK ((image_height IS NOT NULL) = (kind = 'image')),
    CHECK ((file_count IS NOT NULL) = (kind = 'file'))
) STRICT;

CREATE TABLE clip_files (
    clip_id INTEGER NOT NULL REFERENCES clips(id) ON DELETE CASCADE,
    position INTEGER NOT NULL CHECK (position >= 0),
    path_utf16le BLOB NOT NULL
        CHECK (length(path_utf16le) > 0 AND length(path_utf16le) % 2 = 0),
    PRIMARY KEY (clip_id, position)
) STRICT, WITHOUT ROWID;

CREATE TABLE clip_images (
    clip_id INTEGER PRIMARY KEY REFERENCES clips(id) ON DELETE CASCADE,
    png BLOB NOT NULL CHECK (length(png) > 0)
) STRICT;

CREATE INDEX clips_display_order ON clips(pinned DESC, activity_seq DESC);
CREATE INDEX clips_digest ON clips(content_digest);
"#;
