-- Unmatched files of a local-folder library: the local identity they are
-- listed under and the metadata their NFO files and artwork give.
ALTER TABLE opendal_files ADD COLUMN local_key TEXT;
ALTER TABLE opendal_files ADD COLUMN local_meta TEXT;
CREATE INDEX idx_opendal_files_local_key ON opendal_files(addon_id, media_kind, local_key);
