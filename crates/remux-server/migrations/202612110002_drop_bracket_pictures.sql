-- Xtream panels can send a picture as "[", [""] or a JSON array around the
-- address, and such values were stored as is. None is a path or an address, so
-- drop them; the next IPTV refresh adds back the address an array held.
DELETE FROM media_images WHERE path LIKE '[%';
