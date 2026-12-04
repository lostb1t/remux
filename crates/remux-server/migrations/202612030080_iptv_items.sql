-- One index per IPTV add-on for everything it offers as versions of library
-- items: movies, series and episodes, filled from the provider only. Replaces
-- iptv_vod, iptv_series and iptv_episodes (never in a release). Refresh IPTV
-- fills it again; episodes are read the first time one is asked for.
DROP TABLE IF EXISTS iptv_episodes;
DROP TABLE IF EXISTS iptv_series;
DROP TABLE IF EXISTS iptv_vod;
-- The stored VOD list hashes would make the next refresh skip the rewrite.
DELETE FROM settings WHERE key LIKE 'iptv_vod_hash:%';

CREATE TABLE iptv_items (
    addon_id      BLOB    NOT NULL REFERENCES addons(id) ON DELETE CASCADE,
    -- 'movie', 'series' or 'episode'.
    kind          TEXT    NOT NULL,
    -- The provider's series id: a series' own, an episode's series.
    series_id     TEXT,
    -- Match keys of movies and series.
    tmdb_id       INTEGER,
    title_key     TEXT,
    year          INTEGER,
    -- Episodes.
    season        INTEGER,
    episode       INTEGER,
    -- Movies and episodes: the version's name and stream.
    name          TEXT,
    url           TEXT,
    -- Series: the list's `last_modified`, the one its episodes were read at,
    -- and whether they were read at all.
    last_modified TEXT,
    read_modified TEXT,
    episodes_read INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX idx_iptv_items_tmdb ON iptv_items (addon_id, kind, tmdb_id);
CREATE INDEX idx_iptv_items_title ON iptv_items (addon_id, kind, title_key, year);
CREATE UNIQUE INDEX idx_iptv_items_series ON iptv_items (addon_id, series_id)
    WHERE kind = 'series';
CREATE INDEX idx_iptv_items_episode ON iptv_items (addon_id, series_id, season, episode)
    WHERE kind = 'episode';
