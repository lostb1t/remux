-- The titles of a catalog that are not stored as media rows (see
-- `catalog_placeholders` in the server configuration): their place in the
-- catalog and what a row needs to show and open one. Replaced whole by each
-- complete catalog import; empty unless the option is on.
CREATE TABLE catalog_placeholders (
    catalog_id   BLOB    NOT NULL,
    position     INTEGER NOT NULL,
    mirror_id    BLOB    NOT NULL,
    media_id     BLOB    NOT NULL,
    kind         TEXT    NOT NULL,
    title        TEXT    NOT NULL,
    released_at  TEXT,
    external_ids TEXT    NOT NULL,
    poster       TEXT,
    PRIMARY KEY (catalog_id, position)
) WITHOUT ROWID;

CREATE INDEX idx_catalog_placeholders_mirror ON catalog_placeholders (mirror_id, position);
CREATE INDEX idx_catalog_placeholders_media ON catalog_placeholders (media_id);
