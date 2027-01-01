-- How many days a web image stays the same, for one whose provider says it
-- changes within a month. Its tag is worked out from this (`MediaImage::tag`).
ALTER TABLE media_images ADD COLUMN valid_days INTEGER;
