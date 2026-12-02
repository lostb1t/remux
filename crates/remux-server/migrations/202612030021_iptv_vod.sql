-- An Xtream add-on's VOD movies, kept so a library movie's page can offer
-- them as versions with one indexed lookup instead of downloading the
-- provider's whole VOD list. Refresh IPTV replaces an add-on's rows.
-- `title_key` is the normalized title, matched (with `year`) only when the
-- TMDB ids do not decide.
CREATE TABLE iptv_vod (
    addon_id  BLOB    NOT NULL REFERENCES addons(id) ON DELETE CASCADE,
    tmdb_id   INTEGER,
    title_key TEXT,
    year      INTEGER,
    name      TEXT    NOT NULL,
    url       TEXT    NOT NULL
);

CREATE INDEX idx_iptv_vod_tmdb ON iptv_vod(addon_id, tmdb_id);
CREATE INDEX idx_iptv_vod_title ON iptv_vod(addon_id, title_key, year);
