-- Records every showing of a programme the guide lists. The showings it plans
-- are ordinary rows in recording_timers.
CREATE TABLE recording_series_timers (
    id                       BLOB PRIMARY KEY NOT NULL,
    user_id                  BLOB,
    title                    TEXT NOT NULL,
    description              TEXT,
    image_url                TEXT,
    channel_id               BLOB NOT NULL,
    channel_name             TEXT NOT NULL,
    iptv_source_id           TEXT,
    -- The showing it was made from, whose time of day `record_any_time` = 0 keeps to.
    start_at                 DATETIME NOT NULL,
    end_at                   DATETIME NOT NULL,
    record_any_time          INTEGER NOT NULL DEFAULT 1,
    record_any_channel       INTEGER NOT NULL DEFAULT 0,
    record_new_only          INTEGER NOT NULL DEFAULT 1,
    skip_episodes_in_library INTEGER NOT NULL DEFAULT 0,
    -- 0: keep all.
    keep_up_to               INTEGER NOT NULL DEFAULT 0,
    pre_padding_secs         INTEGER NOT NULL DEFAULT 0,
    post_padding_secs        INTEGER NOT NULL DEFAULT 0,
    created_at               DATETIME NOT NULL
);

ALTER TABLE recording_timers ADD COLUMN series_timer_id BLOB;

CREATE INDEX idx_recording_timers_series ON recording_timers(series_timer_id)
    WHERE series_timer_id IS NOT NULL;
