-- Videos the last scan of a file addon left out of `opendal_files`, and why.
CREATE TABLE opendal_skipped (
    addon_id TEXT NOT NULL REFERENCES addons(id) ON DELETE CASCADE,
    path     TEXT NOT NULL,
    reason   TEXT NOT NULL,
    PRIMARY KEY (addon_id, path)
);
