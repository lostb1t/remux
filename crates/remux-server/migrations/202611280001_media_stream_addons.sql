-- Stream freshness per (item, addon). Streams come from individual addons, so
-- each addon's fetch for an item is timed on its own: users whose addon sets
-- overlap share the fetches of the addons they have in common, and an addon
-- that fails doesn't make the others fetch again. A user is only served rows
-- from the addons they are scoped to, from each addon's latest fetch.
--
-- `media.streams_refreshed_at` stays for stream rows without an addon. Existing
-- addon rows get no entry here: they are past the 60 s TTL already, so the
-- next request for an item fetches its addons again either way.
CREATE TABLE IF NOT EXISTS media_stream_addons (
    media_id     BLOB     NOT NULL REFERENCES media(id) ON DELETE CASCADE,
    addon_id     BLOB     NOT NULL REFERENCES addons(id) ON DELETE CASCADE,
    refreshed_at DATETIME NOT NULL,
    PRIMARY KEY (media_id, addon_id)
);
