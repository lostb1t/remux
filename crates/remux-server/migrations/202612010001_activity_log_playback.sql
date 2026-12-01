-- Playback entries carry their own sentence ("alice is playing X on Y") and
-- the item they are about, like Jellyfin's activity log.
ALTER TABLE activity_log ADD COLUMN name TEXT;
ALTER TABLE activity_log ADD COLUMN item_id TEXT;
