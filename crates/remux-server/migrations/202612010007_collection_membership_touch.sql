-- A collection without its own image gets a generated cover whose image tag
-- is built from `updated_at`, so the tag has to change when the members
-- change, not only when the collection row is rewritten. These triggers move
-- the collection's `updated_at` whenever a manual or catalog member is added,
-- removed (also by a cascade from the member's delete) or reordered. Upserts
-- that change nothing write no relation row, so they don't fire.
CREATE TRIGGER IF NOT EXISTS media_relations_touch_collection_insert
AFTER INSERT ON media_relations
WHEN NEW.role IN ('collection', 'catalog')
BEGIN
    UPDATE media SET updated_at = strftime('%Y-%m-%d %H:%M:%f', 'now')
    WHERE id = NEW.left_media_id AND kind IN ('collection', 'folder');
END;

CREATE TRIGGER IF NOT EXISTS media_relations_touch_collection_delete
AFTER DELETE ON media_relations
WHEN OLD.role IN ('collection', 'catalog')
BEGIN
    UPDATE media SET updated_at = strftime('%Y-%m-%d %H:%M:%f', 'now')
    WHERE id = OLD.left_media_id AND kind IN ('collection', 'folder');
END;

CREATE TRIGGER IF NOT EXISTS media_relations_touch_collection_update
AFTER UPDATE OF left_media_id, right_media_id, weight, role ON media_relations
WHEN OLD.role IN ('collection', 'catalog') OR NEW.role IN ('collection', 'catalog')
BEGIN
    UPDATE media SET updated_at = strftime('%Y-%m-%d %H:%M:%f', 'now')
    WHERE id IN (OLD.left_media_id, NEW.left_media_id)
      AND kind IN ('collection', 'folder');
END;
