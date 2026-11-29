-- `NonEmptyString` now rejects whitespace-only text, and a row whose value it
-- rejects fails to load. Clear the blank descriptions and IMDb ids stored
-- before that, so those items still load and get filled on the next refresh.
UPDATE media
SET description = NULL
WHERE description IS NOT NULL
  AND trim(description, ' ' || char(9) || char(10) || char(11) || char(12) || char(13) || char(160)) = '';

UPDATE media
SET external_ids = json_remove(external_ids, '$.imdb')
WHERE json_type(external_ids, '$.imdb') = 'text'
  AND trim(json_extract(external_ids, '$.imdb'), ' ' || char(9) || char(10) || char(11) || char(12) || char(13) || char(160)) = '';
