-- Library listings filter one kind by release availability, count the matches
-- and sort a page by name. Every kind shares the `media` table, so walking
-- `idx_media_kind_released_at` and reading each matching row to check its
-- dates touches pages spread over the whole table: one Movies count on a large
-- library read ~170k pages. With the dates in the index the count is answered
-- from the index alone, and a name-sorted page walks it in order and reads only
-- the rows it returns.
CREATE INDEX IF NOT EXISTS idx_media_kind_title_avail
    ON media(kind, title COLLATE NOCASE, digital_released_at, released_at);
