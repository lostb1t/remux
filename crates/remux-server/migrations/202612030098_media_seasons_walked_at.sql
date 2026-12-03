-- When a refresh last walked every season of a series. A scheduled refresh
-- leaves out closed seasons, except once a month (or when this is NULL).
ALTER TABLE media ADD COLUMN seasons_walked_at DATETIME;
