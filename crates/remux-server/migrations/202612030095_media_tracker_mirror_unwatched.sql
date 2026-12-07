-- Opt-in, per connection: un-play an item locally when it is no longer
-- watched on the tracker.
ALTER TABLE user_media_trackers ADD COLUMN mirror_unwatched INTEGER NOT NULL DEFAULT 0;

-- What the last complete import of a connection found watched there, named
-- the way the tracker names it, never by local item: one that fails to match
-- the library on some import is not read as un-watched. Only an item listed
-- here and missing from the next complete import is un-played, and only then
-- matched to a local item. Kept only while mirror_unwatched is on.
CREATE TABLE user_media_tracker_imports (
    tracker_id BLOB    NOT NULL REFERENCES user_media_trackers(id) ON DELETE CASCADE,
    -- The tracker's own id for the movie or series, else its imdb, tmdb or
    -- tvdb id; plus season and episode for an episode.
    item       TEXT    NOT NULL,
    -- The ids it came with, to find the local item once it is gone.
    imdb       TEXT,
    tmdb       INTEGER,
    tvdb       INTEGER,
    season     INTEGER,
    episode    INTEGER,
    PRIMARY KEY (tracker_id, item)
) WITHOUT ROWID;
