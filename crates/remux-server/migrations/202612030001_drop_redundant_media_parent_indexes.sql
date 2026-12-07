-- These two single-column indexes are prefixes of composite indexes that
-- already serve every query using them, so they only cost disk and an extra
-- B-tree update on each media insert, delete and parent move:
--   parent_id      -> idx_media_parent_kind_idx (parent_id, kind, idx) and
--                     idx_media_parent_kind_release (parent_id, kind, ...)
--   grandparent_id -> idx_media_grandparent_kind_idx (grandparent_id, ...) and
--                     idx_media_kind_grandparent (kind, grandparent_id)
-- An `= ?` or `IN (...)` on either column implies NOT NULL, so the partial
-- composite indexes qualify; `IS NULL` still searches the non-partial ones.
-- Their leftover sqlite_stat1 rows are ignored by the planner and replaced by
-- the next ANALYZE.
DROP INDEX IF EXISTS idx_media_parent_id;
DROP INDEX IF EXISTS idx_media_grandparent_id;
