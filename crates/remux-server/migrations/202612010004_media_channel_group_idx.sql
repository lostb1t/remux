-- A channel's IPTV group counts as one of its tags, so the `Tags` filter and
-- every tag-based user policy look channels up by group. The group lives in
-- `external_ids` JSON, and without an index each such query parsed every
-- channel's JSON. This partial expression index holds only channels; the
-- queries use the identical expression and the literal 'tv_channel', which is
-- what lets SQLite pick it.
CREATE INDEX IF NOT EXISTS idx_media_channel_group
    ON media(lower(json_extract(external_ids, '$.iptv_group')))
    WHERE kind = 'tv_channel';
