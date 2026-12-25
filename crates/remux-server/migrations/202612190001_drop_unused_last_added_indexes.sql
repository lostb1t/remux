-- The DateLastContentAdded sort only reads a series' newest episode
-- (idx_media_episode_last_added); these two were never needed.
DROP INDEX IF EXISTS idx_media_parent_episode_last_added;
DROP INDEX IF EXISTS idx_media_parent_season_last_added;
