-- Format tags and cover art read from the file itself (LocalMeta JSON), for
-- files indexed under a local identity.
ALTER TABLE opendal_files ADD COLUMN embedded_meta TEXT;
