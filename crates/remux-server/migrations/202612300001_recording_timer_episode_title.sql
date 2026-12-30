-- The guide's second line, e.g. the teams of a match. Finished recordings are
-- named by it, when their programme is long gone from the guide.
ALTER TABLE recording_timers ADD COLUMN episode_title TEXT;
