-- The recordings folder a recording was started in: the setting can change
-- while it runs.
ALTER TABLE recording_timers ADD COLUMN folder TEXT;

-- A programme is recorded once, also when two requests for it, or one and a
-- guide refresh, come at the same time.
CREATE UNIQUE INDEX idx_recording_timers_active_program
    ON recording_timers(program_id)
    WHERE program_id IS NOT NULL AND status IN ('new', 'in_progress');
