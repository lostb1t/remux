-- Refresh IPTV now keeps the match keys of every provider series, not only
-- those matching a library series, so a series added to the library later
-- can have its episodes read the first time one is asked for.
-- `episodes_read` marks the series whose episodes were read; every series
-- stored so far was.
ALTER TABLE iptv_series ADD COLUMN episodes_read INTEGER NOT NULL DEFAULT 0;
UPDATE iptv_series SET episodes_read = 1;
