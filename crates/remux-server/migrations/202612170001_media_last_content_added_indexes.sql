-- Covering partial index for the DateLastContentAdded sort subquery
-- (newest episode by grandparent_id). `created_at IS NOT NULL` scopes the
-- partial predicate so SQLite does not substitute this index for general
-- grandparent_id or in-progress listing lookups.
CREATE INDEX IF NOT EXISTS idx_media_episode_last_added
    ON media(grandparent_id, kind, created_at)
    WHERE kind = 'episode' AND grandparent_id IS NOT NULL AND created_at IS NOT NULL;
