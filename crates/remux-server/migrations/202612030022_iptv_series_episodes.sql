-- An Xtream add-on's series episodes, kept so a library episode can offer
-- them as versions with one indexed lookup. Refresh IPTV fills them, asking
-- the provider (`get_series_info`) only for series that match a library
-- series and whose `last_modified` changed since the last refresh.
CREATE TABLE iptv_series (
    addon_id      BLOB    NOT NULL REFERENCES addons(id) ON DELETE CASCADE,
    series_id     TEXT    NOT NULL,
    tmdb_id       INTEGER,
    title_key     TEXT,
    year          INTEGER,
    last_modified TEXT,
    PRIMARY KEY (addon_id, series_id)
);

CREATE INDEX idx_iptv_series_tmdb ON iptv_series(addon_id, tmdb_id);
CREATE INDEX idx_iptv_series_title ON iptv_series(addon_id, title_key, year);

CREATE TABLE iptv_episodes (
    addon_id  BLOB    NOT NULL,
    series_id TEXT    NOT NULL,
    season    INTEGER NOT NULL,
    episode   INTEGER NOT NULL,
    name      TEXT    NOT NULL,
    url       TEXT    NOT NULL,
    FOREIGN KEY (addon_id, series_id)
        REFERENCES iptv_series(addon_id, series_id) ON DELETE CASCADE
);

CREATE INDEX idx_iptv_episodes_number
    ON iptv_episodes(addon_id, series_id, season, episode);
