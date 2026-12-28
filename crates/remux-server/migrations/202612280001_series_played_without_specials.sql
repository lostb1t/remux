-- A series is played without its specials now (#1038). Give the ones that only
-- had specials left the played mark they never got.
INSERT INTO user_media_state (user_id, media_id, play_count, played_at)
SELECT s.user_id, s.series_id, 1, s.played_at
FROM (
    SELECT ums.user_id, ep.grandparent_id AS series_id, MAX(ums.played_at) AS played_at
    FROM user_media_state ums
    CROSS JOIN media ep ON ep.id = ums.media_id
    WHERE ums.play_count > 0
      AND ep.kind = 'episode'
      AND ep.grandparent_id IS NOT NULL
      AND COALESCE(ep.parent_idx, 1) <> 0
    GROUP BY ums.user_id, ep.grandparent_id
) s
WHERE EXISTS (
    SELECT 1 FROM media special
    WHERE special.kind = 'episode'
      AND special.grandparent_id = s.series_id
      AND special.parent_idx = 0
)
AND NOT EXISTS (
    SELECT 1 FROM media e
    WHERE e.kind = 'episode'
      AND e.grandparent_id = s.series_id
      AND COALESCE(e.parent_idx, 1) <> 0
      AND NOT EXISTS (
          SELECT 1 FROM user_media_state seen
          WHERE seen.user_id = s.user_id
            AND seen.media_id = e.id
            AND seen.play_count > 0
      )
)
ON CONFLICT (user_id, media_id) DO UPDATE
SET play_count = 1, played_at = excluded.played_at
WHERE user_media_state.play_count = 0;
