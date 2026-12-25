-- The library that lists live TV recordings, for apps without a live TV section.
-- Hidden while a user has no recording to see. Fixed id: services/recording.rs.
INSERT OR IGNORE INTO media (id, title, kind, collection_kind, collection_media_kind, collection_default_sort, collection_default_sort_order, collection_latest_auto_unplayed, collection_latest_sort_digital, external_ids, locked_fields, promoted, enabled, sort_order, created_at, updated_at) VALUES
    (x'a1b2c3d4000040008000000000000006', 'Recordings', 'collection', 'smart', 'recording', '["DateCreated"]', '["Descending"]', 0, 0, '{}', '[]', 1, 1, 95, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP);
