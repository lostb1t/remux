-- One devices row per sign-in, as in Jellyfin: the access token is the primary
-- key and (user_id, id) is a plain index, so a device can have several rows.
-- A sign-in deletes the device's rows that existed when it started and then
-- inserts its own, so sign-ins from one device that overlap all keep a working
-- token.
CREATE TABLE devices_new (
    access_token     TEXT    NOT NULL PRIMARY KEY,
    user_id          TEXT    NOT NULL,
    id               TEXT    NOT NULL,
    name             TEXT    NOT NULL,
    app_name         TEXT    NOT NULL,
    app_version      TEXT    NOT NULL,
    last_activity_at TEXT    NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now')),
    capabilities     TEXT,
    remote_ip        TEXT,
    created_at       TEXT,
    device_profile   TEXT,
    is_4k_capable    INTEGER
);

INSERT INTO devices_new
    (access_token, user_id, id, name, app_name, app_version, last_activity_at,
     capabilities, remote_ip, created_at, device_profile, is_4k_capable)
SELECT
    access_token, user_id, id, name, app_name, app_version, last_activity_at,
    capabilities, remote_ip, created_at, device_profile, is_4k_capable
FROM devices;

DROP TABLE devices;
ALTER TABLE devices_new RENAME TO devices;

CREATE INDEX idx_devices_user_device ON devices (user_id, id);
