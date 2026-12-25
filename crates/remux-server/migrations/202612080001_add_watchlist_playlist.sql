-- A playlist of the requesting user's own watchlist, so every client that can
-- add to a playlist can also edit the watchlist. Like the Watchlist collection
-- its items come from the user's watchlist mark, newest first, and it stores
-- none of its own; adding or removing an item sets or clears the mark (see
-- `WATCHLIST_PLAYLIST_ID`). Public, so every user lists it.
INSERT OR IGNORE INTO media (id, title, kind, public, collection_kind, collection_media_kind, collection_smart_filter, collection_default_sort, collection_default_sort_order, external_ids, locked_fields, created_at, updated_at) VALUES
    (x'a1b2c3d4000040008000000000000005', 'Watchlist', 'playlist', 1, 'smart', 'mixed', '{"match_mode":"all","groups":[{"match_mode":"all","rules":[{"field":"watchlist","value":true}]}]}', '["DateWatchlisted"]', '["Descending"]', '{}', '[]', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP);
