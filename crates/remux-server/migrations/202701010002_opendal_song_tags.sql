-- What a song's own tags say (JSON). The columns next to it keep what the folder
-- and file names say: ids are built from those, and they are the fallback.
ALTER TABLE opendal_files ADD COLUMN tags TEXT;
