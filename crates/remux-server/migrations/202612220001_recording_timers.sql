-- Scheduled live TV recordings. What a recording needs is copied from the
-- guide: a guide refresh gives a moved programme a new id and deletes the old
-- row, and a channel can be re-imported, so neither is a foreign key.
CREATE TABLE recording_timers (
    id                BLOB PRIMARY KEY NOT NULL,
    user_id           BLOB,
    channel_id        BLOB NOT NULL,
    channel_name      TEXT NOT NULL,
    iptv_source_id    TEXT,
    program_id        BLOB,
    title             TEXT NOT NULL,
    description       TEXT,
    season            INTEGER,
    episode           INTEGER,
    program_kind      TEXT,
    image_url         TEXT,
    start_at          DATETIME NOT NULL,
    end_at            DATETIME NOT NULL,
    pre_padding_secs  INTEGER NOT NULL DEFAULT 0,
    post_padding_secs INTEGER NOT NULL DEFAULT 0,
    -- new | in_progress | completed | cancelled | error
    status            TEXT NOT NULL DEFAULT 'new',
    error             TEXT,
    -- The finished file, once there is one.
    path              TEXT,
    created_at        DATETIME NOT NULL
);

CREATE INDEX idx_recording_timers_status ON recording_timers(status, start_at);
CREATE INDEX idx_recording_timers_program ON recording_timers(program_id);

-- Managing live TV did nothing until now and was on for everyone. It now lets
-- a user record, and Jellyfin has it off unless an admin turns it on. Admins
-- can always record.
UPDATE users
SET policy = json_set(policy, '$.EnableLiveTvManagement', json('false'))
WHERE policy IS NOT NULL
  AND is_admin = 0;
