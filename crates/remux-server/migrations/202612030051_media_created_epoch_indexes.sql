-- DateCreated sorts back "recently added" rows and library pages sorted by
-- date added. A library page filters one kind, and `idx_media_created_at_sort`
-- has no kind column, so SQLite walked a kind index instead, read every row of
-- the kind and sorted them all to return one page (~177k pages for Movies on a
-- large library). A (kind, date) index lets the page walk the kind's rows in
-- date order and stop after LIMIT rows.
--
-- The sort expression becomes `unixepoch(created_at)` (DATE_CREATED_ORDER_EXPR
-- in src/db/media.rs): same order and ties as `datetime(created_at)`, but an
-- integer key, so both indexes together are only slightly larger than the
-- text-keyed index they replace. The kind-less index stays for /items/latest
-- without a ParentId or IncludeItemTypes.
DROP INDEX IF EXISTS idx_media_created_at_sort;
CREATE INDEX IF NOT EXISTS idx_media_created_epoch
    ON media(unixepoch(created_at));
CREATE INDEX IF NOT EXISTS idx_media_kind_created_epoch
    ON media(kind, unixepoch(created_at));
