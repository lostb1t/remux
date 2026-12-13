-- Refresh IPTV channels and guides every 24 hours, as Jellyfin's Refresh Guide
-- task does by default. A server that already schedules the task keeps its own.
INSERT INTO task_triggers (id, task_id, kind, time_limit_hours, cron)
SELECT 'default-refreshiptv-interval', 'RefreshIptv', 'IntervalTrigger', NULL, '0 0 */24 * * *'
WHERE NOT EXISTS (SELECT 1 FROM task_triggers WHERE LOWER(task_id) = 'refreshiptv');
