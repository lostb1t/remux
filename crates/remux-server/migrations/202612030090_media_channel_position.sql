-- A channel's position in its provider's list, written by Refresh IPTV for
-- add-ons whose Channel order is Provider. NULL for every other row.
ALTER TABLE media ADD COLUMN channel_position INTEGER;
