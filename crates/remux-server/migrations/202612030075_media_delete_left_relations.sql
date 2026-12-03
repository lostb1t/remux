-- `media_relations.left_media_id` has no foreign key, so deleting a media row
-- left the relations it is the left side of behind (a title's cast, genres,
-- studios and countries, an episode's guest stars, a collection's or
-- playlist's members). This trigger drops them on every delete path, and it
-- also fires for rows removed by the `parent_id` cascade. `left_media_id`
-- leads `uniq_media_relation`, so each deleted row costs one index lookup.
CREATE TRIGGER IF NOT EXISTS media_delete_left_relations
AFTER DELETE ON media
FOR EACH ROW
BEGIN
    DELETE FROM media_relations WHERE left_media_id = OLD.id;
END;

-- Drop the orphans earlier deletes left behind. Catalog memberships are kept:
-- their left side is the catalog's derived id, which has no media row.
DELETE FROM media_relations
WHERE role IS NOT 'catalog'
  AND NOT EXISTS (SELECT 1 FROM media m WHERE m.id = media_relations.left_media_id);
