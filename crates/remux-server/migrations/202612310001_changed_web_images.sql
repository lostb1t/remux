-- A provider can redraw a picture behind the same address. What was last sent
-- is remembered by its fingerprint, so that a new one gets a new image id, and
-- `check_after` says when it is worth asking the provider again.
ALTER TABLE media_images ADD COLUMN content TEXT;
ALTER TABLE media_images ADD COLUMN etag TEXT;
ALTER TABLE media_images ADD COLUMN check_after DATETIME;
CREATE INDEX idx_media_images_check_after ON media_images(check_after)
    WHERE check_after IS NOT NULL;

INSERT OR IGNORE INTO task_triggers (id, task_id, kind, time_limit_hours, cron) VALUES
    ('default-refreshchangedimages-daily', 'RefreshChangedImages', 'DailyTrigger', NULL, '0 0 4 * * *');
