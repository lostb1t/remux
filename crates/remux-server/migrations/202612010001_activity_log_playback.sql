-- The item an entry is about, like the movie or episode a playback entry is
-- for. The entry's label ("alice is playing X on Y") is built when it is read.
ALTER TABLE activity_log ADD COLUMN item_id TEXT;
ALTER TABLE activity_log ADD COLUMN item_name TEXT;
