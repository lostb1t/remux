-- Opt-in, per connection: hold what a finished watch would send to the tracker
-- for this many minutes, and skip it when another app has reported the item
-- meanwhile. An unfinished stop is held too, to be sent as a resume point. 0 sends at once, as before.
ALTER TABLE user_media_trackers ADD COLUMN defer_minutes INTEGER NOT NULL DEFAULT 0;

-- With a deferred push, also leave out what looks like an app syncing an
-- offline watch rather than someone watching: a finish whose item advanced much
-- faster than the time the session lasted.
ALTER TABLE user_media_trackers ADD COLUMN skip_syncs INTEGER NOT NULL DEFAULT 0;

-- The watches held back, so a restart does not lose them. One per connection
-- and item: a newer one replaces the older.
CREATE TABLE user_media_tracker_deferred (
    tracker_id  BLOB     NOT NULL REFERENCES user_media_trackers(id) ON DELETE CASCADE,
    media_id    BLOB     NOT NULL,
    -- When the item was watched, which is what the tracker is told.
    happened_at DATETIME NOT NULL,
    -- When to look at it again.
    due_at      DATETIME NOT NULL,
    -- NULL for a finished watch; for an unfinished one, where playback
    -- stopped, to be sent as a resume point.
    position_ticks INTEGER,
    attempts    INTEGER  NOT NULL DEFAULT 0,
    PRIMARY KEY (tracker_id, media_id)
) WITHOUT ROWID;

CREATE INDEX idx_user_media_tracker_deferred_due
    ON user_media_tracker_deferred(due_at);
