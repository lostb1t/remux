-- How many of the first items of a collection's Latest row are shuffled each
-- day. NULL or 0: none.
ALTER TABLE media ADD COLUMN collection_latest_shuffle INTEGER;
