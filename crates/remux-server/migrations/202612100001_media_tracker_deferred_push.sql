-- Opt-in, per connection: hold what a finished watch would send to the tracker
-- for this many minutes, and skip it when another app has reported the item
-- meanwhile. 0 sends at once, as before.
ALTER TABLE user_media_trackers ADD COLUMN defer_minutes INTEGER NOT NULL DEFAULT 0;

-- The watches held back, so a restart does not lose them. One per connection
-- and item: a newer one replaces the older.
CREATE TABLE user_media_tracker_deferred (
    tracker_id  BLOB     NOT NULL REFERENCES user_media_trackers(id) ON DELETE CASCADE,
    media_id    BLOB     NOT NULL,
    -- When the item was watched, which is what the tracker is told.
    happened_at DATETIME NOT NULL,
    -- When to look at it again.
    due_at      DATETIME NOT NULL,
    attempts    INTEGER  NOT NULL DEFAULT 0,
    PRIMARY KEY (tracker_id, media_id)
) WITHOUT ROWID;

CREATE INDEX idx_user_media_tracker_deferred_due
    ON user_media_tracker_deferred(due_at);
