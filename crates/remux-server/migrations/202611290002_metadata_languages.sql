-- Title and description in languages other than the server's
-- `preferred_metadata_language`, which stays on `media.title` /
-- `media.description`. `kind` copies `media.kind` for title search.
-- `source` is 'manual' for an admin's text, which provider refreshes keep.
CREATE TABLE IF NOT EXISTS media_translations (
    media_id      TEXT     NOT NULL REFERENCES media(id) ON DELETE CASCADE,
    language      TEXT     NOT NULL,
    kind          TEXT     NOT NULL,
    title         TEXT,
    description   TEXT,
    source        TEXT     NOT NULL DEFAULT 'provider',
    updated_at    DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
    PRIMARY KEY (media_id, language)
);

CREATE INDEX IF NOT EXISTS idx_media_translations_search
    ON media_translations(language, kind, title, media_id);

-- Images in one of those languages, e.g. a localized poster. NULL is the
-- image every other reader sees. SQLite treats NULLs in a UNIQUE constraint
-- as distinct, so (media_id, image_type, image_index, language) is enforced
-- as two partial indexes, one per case.
PRAGMA foreign_keys = OFF;

CREATE TABLE media_images_new (
    id          TEXT     NOT NULL PRIMARY KEY,
    media_id    TEXT     NOT NULL REFERENCES media(id) ON DELETE CASCADE,
    image_type  TEXT     NOT NULL,
    image_index INTEGER  NOT NULL DEFAULT 0,
    path        TEXT     NOT NULL,
    width       INTEGER,
    height      INTEGER,
    created_at  DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
    language    TEXT
);

INSERT INTO media_images_new
    (id, media_id, image_type, image_index, path, width, height, created_at)
SELECT id, media_id, image_type, image_index, path, width, height, created_at
FROM media_images;
DROP TABLE media_images;
ALTER TABLE media_images_new RENAME TO media_images;

CREATE INDEX IF NOT EXISTS idx_media_images_media_id ON media_images(media_id);
CREATE UNIQUE INDEX uniq_media_images_default
    ON media_images (media_id, image_type, image_index)
    WHERE language IS NULL;
CREATE UNIQUE INDEX uniq_media_images_language
    ON media_images (media_id, image_type, image_index, language)
    WHERE language IS NOT NULL;

PRAGMA foreign_keys = ON;
