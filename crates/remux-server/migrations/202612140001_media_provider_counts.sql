-- A series' episode and season counts as the metadata provider reports them,
-- for a series that is only partly stored.
ALTER TABLE media ADD COLUMN provider_episode_count INTEGER;
ALTER TABLE media ADD COLUMN provider_season_count INTEGER;
