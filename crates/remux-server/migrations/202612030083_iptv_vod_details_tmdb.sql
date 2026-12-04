-- VOD movies in `iptv_items` keep the provider's stream id, so a list
-- refresh updates each movie in place, and whether its details
-- (`get_vod_info`) were read for the TMDB id the list left out. That read
-- happens when a library movie matches the copy by title and year only; its
-- answer goes in `tmdb_id` (still NULL when the details have no id either).
ALTER TABLE iptv_items ADD COLUMN vod_id TEXT;
ALTER TABLE iptv_items ADD COLUMN details_read INTEGER NOT NULL DEFAULT 0;

CREATE UNIQUE INDEX idx_iptv_items_movie ON iptv_items (addon_id, vod_id)
    WHERE kind = 'movie';

-- Stored movies have no stream id; Refresh IPTV fills them again.
DELETE FROM iptv_items WHERE kind = 'movie';
DELETE FROM settings WHERE key LIKE 'iptv_vod_hash:%';
