-- What a tracker last reported as its activity marker, and when its history
-- was last read in full. A scheduled import compares the marker first and
-- skips the full read while nothing changed.
ALTER TABLE user_media_trackers ADD COLUMN activity_marker TEXT;
ALTER TABLE user_media_trackers ADD COLUMN imported_at DATETIME;
