-- Covering partial indexes dedicated to the DateLastContentAdded sort
-- subqueries (newest episode by grandparent_id for series, newest episode
-- or season by parent_id for seasons and series). Filtering on `kind`
-- excludes streams/movies (keeping the indexes small), and
-- `created_at IS NOT NULL` scopes the partial predicates so SQLite does
-- not substitute these indexes for general parent_id / grandparent_id or
-- in-progress listing lookups.
CREATE INDEX IF NOT EXISTS idx_media_episode_last_added
    ON media(grandparent_id, kind, created_at)
    WHERE kind = 'episode' AND grandparent_id IS NOT NULL AND created_at IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_media_parent_episode_last_added
    ON media(parent_id, kind, created_at)
    WHERE kind = 'episode' AND parent_id IS NOT NULL AND created_at IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_media_parent_season_last_added
    ON media(parent_id, kind, created_at)
    WHERE kind = 'season' AND parent_id IS NOT NULL AND created_at IS NOT NULL;
