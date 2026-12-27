-- Seed the built-in TheIntroDB segment addon at the bottom of the addon list.
INSERT OR IGNORE INTO addons (id, name, preset, resources, types, enabled, priority, created_at, updated_at)
SELECT unhex(replace('91e4b5d6-6a8f-4cd7-9e03-27be4cee4a16', '-', '')), 'TheIntroDB', '{"kind":"theintrodb","config":{}}', '["segment"]', '["movie","episode"]', 1, (SELECT COALESCE(MAX(priority), 0) + 10 FROM addons), strftime('%Y-%m-%dT%H:%M:%SZ', 'now'), strftime('%Y-%m-%dT%H:%M:%SZ', 'now');
