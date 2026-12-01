-- Pull history and progress from connected trackers every six hours. The task
-- returns at once when no tracker addon is installed.
INSERT OR IGNORE INTO task_triggers (id, task_id, kind, time_limit_hours, cron) VALUES
    ('default-importmediatrackers-interval', 'ImportMediaTrackers', 'IntervalTrigger', NULL, '0 0 */6 * * *');
