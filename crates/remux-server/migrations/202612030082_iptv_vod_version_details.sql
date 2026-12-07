-- What an Xtream add-on's VOD versions are labelled, collapsed and ordered
-- by, besides the provider's name: when the panel added each movie and
-- episode, and the frame width its media info gives for an episode. A series
-- row keeps its provider name in `name`: its tags (e.g. an audio language)
-- apply to every episode.
ALTER TABLE iptv_items ADD COLUMN added INTEGER;
ALTER TABLE iptv_items ADD COLUMN width INTEGER;

-- Have Refresh IPTV fill them: forget the stored VOD list hashes (an
-- unchanged list is otherwise not rewritten). The next refresh stores each
-- series' name, as it differs from the stored NULL. Episodes are dropped and
-- read again, with these columns, the first time one is asked for.
DELETE FROM settings WHERE key LIKE 'iptv_vod_hash:%';
DELETE FROM iptv_items WHERE kind = 'episode';
UPDATE iptv_items SET episodes_read = 0, read_modified = NULL WHERE kind = 'series';
