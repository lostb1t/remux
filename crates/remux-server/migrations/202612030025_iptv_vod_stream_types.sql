-- Xtream add-ons saved with "Offer VOD as media streams" on got their types
-- derived as live TV only, so movie and episode stream requests skipped them.
-- Give those rows the types the add-on now declares; a list the admin picked
-- by hand is left alone.
UPDATE addons
SET types = '["tv_channel","movie","series"]'
WHERE json_extract(preset, '$.kind') = 'iptv-xtream'
  AND json_extract(preset, '$.config.vod_as_streams') = 1
  AND json(types) = json('["tv_channel"]');
